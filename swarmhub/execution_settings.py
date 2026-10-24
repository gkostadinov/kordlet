"""Durable owner execution defaults and explicit per-node overrides.

Missing node fields inherit workspace defaults. Explicit null model/effort
means use the worker's private local default, even if the workspace has a value.
No function changes native harness profiles, credentials or an active lease.
"""
from __future__ import annotations

from contextlib import contextmanager
from copy import deepcopy
import hashlib
import json
import os
from pathlib import Path
import re
import time

from .config import identifier
from .store import now
from .worker_modes import DEFAULT_PERMISSION_MODES, permission_modes, validate_permission_mode

HARNESS_NAMES = ("codex", "claude")
REASONING_EFFORTS = {
    "codex": ("none", "minimal", "low", "medium", "high", "xhigh", "max", "ultra"),
    # Values advertised by the installed Claude CLI's --effort help.
    "claude": ("low", "medium", "high", "xhigh", "max"),
}
_KEY = "execution_defaults"
_PROFILE_KEYS = {"permission_mode", "model", "reasoning_effort"}
MAX_MODEL_CACHE = 10 * 1024 * 1024


@contextmanager
def _locked(c):
    with c.lock:
        if c.store.db.in_transaction:
            yield
        else:
            with c.store.transaction():
                yield


def _harness(harness):
    if not isinstance(harness, str) or harness not in HARNESS_NAMES:
        raise ValueError("Unsupported execution harness")
    return harness


def validate_model(model):
    if model is None:
        return None
    if (not isinstance(model, str) or not re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9._:/-]{0,159}", model)
            or "://" in model or "//" in model or any(part in {".", ".."} for part in model.split("/"))):
        raise ValueError("Model must be a bounded model ID without flags, URLs or shell syntax")
    return model


def validate_reasoning_effort(harness, value):
    _harness(harness)
    if value is None:
        return None
    if not isinstance(value, str) or value not in REASONING_EFFORTS[harness]:
        raise ValueError("Unsupported " + harness + " reasoning effort")
    return value


def validate_profile(harness, profile):
    """Validate only owner-controlled keys; return a detached safe argv profile."""
    _harness(harness)
    if not isinstance(profile, dict) or set(profile) - _PROFILE_KEYS:
        raise ValueError("Execution profile accepts only permission_mode, model and reasoning_effort")
    clean = {}
    for field, value in profile.items():
        if field == "permission_mode":
            clean[field] = validate_permission_mode(harness, value)
        elif field == "model":
            clean[field] = validate_model(value)
        else:
            clean[field] = validate_reasoning_effort(harness, value)
    return clean


def _defaults(c):
    defaults = {harness: {"permission_mode": DEFAULT_PERMISSION_MODES[harness], "model": None, "reasoning_effort": None}
                for harness in HARNESS_NAMES}
    stored = c.store.setting(_KEY, {})
    if not isinstance(stored, dict) or set(stored) - set(HARNESS_NAMES):
        raise ValueError("Stored execution defaults are invalid")
    for harness, profile in stored.items():
        defaults[harness].update(validate_profile(harness, profile))
    return defaults


def read_local_model_catalog(settings=None):
    """Read only whitelisted metadata from an existing Codex model cache.

    Cached account-specific availability may change. Identity, instructions and
    all other provider fields are deliberately omitted; no refresh is requested.
    """
    unavailable = {"available": False, "source": "codex_local_cache", "cached": True, "fetched_at": None,
                   "models": [], "reason": "No readable local model cache is available; enter a model ID or use the worker default."}
    try:
        settings = settings or {}
        if not isinstance(settings, dict):
            return unavailable
        configured = settings.get("codex_home") or os.environ.get("CODEX_HOME")
        home = Path(configured).expanduser() if isinstance(configured, str) and configured else Path.home() / ".codex"
        if not home.is_absolute():
            return unavailable
        path = home / "models_cache.json"
        if path.is_symlink() or not path.is_file() or path.stat().st_size > MAX_MODEL_CACHE:
            return unavailable
        with path.open("rb") as stream:
            raw = stream.read(MAX_MODEL_CACHE + 1)
        if len(raw) > MAX_MODEL_CACHE:
            return unavailable
        value = json.loads(raw)
        rows = value.get("models") if isinstance(value, dict) else None
        if not isinstance(rows, list) or len(rows) > 256:
            return unavailable
        models, seen = [], set()
        for item in rows:
            if not isinstance(item, dict):
                continue
            try:
                model = validate_model(item.get("slug"))
            except ValueError:
                continue
            if not model or model.casefold() in seen:
                continue
            label = item.get("display_name")
            if not isinstance(label, str) or not 1 <= len(label) <= 160 or not label.isprintable():
                label = model
            levels = item.get("supported_reasoning_levels", [])
            efforts = []
            if isinstance(levels, list):
                for level in levels[:32]:
                    effort = level.get("effort") if isinstance(level, dict) else None
                    if isinstance(effort, str) and effort in REASONING_EFFORTS["codex"] and effort not in efforts:
                        efforts.append(effort)
            default = item.get("default_reasoning_level")
            entry = {"id": model, "label": label, "reasoning_efforts": efforts,
                     "default_reasoning_effort": default if default in efforts else None}
            visibility = item.get("visibility")
            if isinstance(visibility, str) and visibility in {"list", "hide"}:
                entry["visibility"] = visibility
            models.append(entry)
            seen.add(model.casefold())
        fetched = value.get("fetched_at")
        if not isinstance(fetched, str) or not 1 <= len(fetched) <= 80 or not fetched.isprintable():
            fetched = None
        return {"available": bool(models), "source": "codex_local_cache", "cached": True,
                "fetched_at": fetched, "models": models,
                "reason": "Cached model metadata; availability and effort support depend on the worker and may change."}
    except (OSError, ValueError, TypeError):
        return unavailable


def get_defaults(c):
    with _locked(c):
        catalog = read_local_model_catalog(c.config.get("execution_settings", {}))
        options = permission_modes()
        for harness in HARNESS_NAMES:
            options[harness]["reasoning_efforts"] = list(REASONING_EFFORTS[harness])
            options[harness]["models"] = []
            options[harness]["reasoning_note"] = "Supported effort levels depend on the selected model and installed worker CLI."
        options["codex"]["models"] = catalog["models"]
        return {"defaults": _defaults(c), "options": options, "model_catalog": catalog}


def _request(c, namespace, key, body):
    if key is None:
        return None, None
    if not isinstance(key, str) or not 1 <= len(key.strip()) <= 160 or any(ord(char) < 32 for char in key):
        raise ValueError("Invalid execution settings idempotency key")
    receipt_key = "execution_request:" + namespace + ":" + hashlib.sha256(key.encode()).hexdigest()
    digest = hashlib.sha256(json.dumps(body, sort_keys=True, allow_nan=False).encode()).hexdigest()
    prior = c.store.setting(receipt_key)
    if prior and prior["digest"] != digest:
        from .controller import Conflict
        raise Conflict("Execution settings idempotency key was already used for different values")
    return receipt_key, {"digest": digest, "prior": prior}


def set_defaults(c, body):
    if not isinstance(body, dict) or set(body) - {"defaults", "idempotency_key"}:
        raise ValueError("Execution defaults accepts defaults and optional idempotency_key")
    values = body.get("defaults")
    if not isinstance(values, dict) or not values or set(values) - set(HARNESS_NAMES):
        raise ValueError("Select Codex or Claude execution defaults")
    clean = {harness: validate_profile(harness, profile) for harness, profile in values.items()}
    with _locked(c):
        receipt_key, request = _request(c, "defaults", body.get("idempotency_key"), clean)
        if request and request["prior"]:
            return deepcopy(request["prior"]["response"])
        defaults = _defaults(c)
        for harness, profile in clean.items():
            defaults[harness].update(profile)
        c.store.set_setting(_KEY, defaults)
        c.store.event("execution.defaults_updated", {"harnesses": sorted(clean), "applies_to": "next_job"})
        response = get_defaults(c)
        if receipt_key:
            c.store.set_setting(receipt_key, {"digest": request["digest"], "response": response})
        return response


def _overrides(node):
    value = node.get("execution_profiles", {})
    if not isinstance(value, dict) or set(value) - set(HARNESS_NAMES):
        raise ValueError("Stored node execution profiles are invalid")
    return {harness: validate_profile(harness, profile) for harness, profile in value.items()}


def effective_profile(c, worker_id, harness):
    identifier(worker_id, "worker id")
    _harness(harness)
    with _locked(c):
        profile = _defaults(c)[harness]
        node = c.store.get("nodes", worker_id) or {}
        profile.update(_overrides(node).get(harness, {}))
        # Omission preserves the worker's private model and provider effort.
        return {field: value for field, value in profile.items() if value is not None}


def node_profiles(c, worker_id):
    """Safe fields for Management.nodes; overrides and effective values differ."""
    identifier(worker_id, "worker id")
    with _locked(c):
        node = c.store.get("nodes", worker_id) or {}
        effective = {harness: effective_profile(c, worker_id, harness) for harness in HARNESS_NAMES}
        return {"execution_profiles": _overrides(node), "effective_profiles": effective,
                "permission_modes": {harness: profile["permission_mode"] for harness, profile in effective.items()},
                "execution_profile_updated_at": node.get("execution_profile_updated_at")}


def set_node_profile(c, worker_id, body):
    identifier(worker_id, "worker id")
    if not isinstance(body, dict) or set(body) - {"modes", "profiles", "idempotency_key"} or not ({"modes", "profiles"} & set(body)):
        raise ValueError("Node execution settings accepts modes, profiles and optional idempotency_key")
    modes, profiles = body.get("modes", {}), body.get("profiles", {})
    for values in (modes, profiles):
        if not isinstance(values, dict) or set(values) - set(HARNESS_NAMES):
            raise ValueError("Node execution settings must select Codex or Claude")
    clean_modes = {harness: None if value is None else validate_permission_mode(harness, value) for harness, value in modes.items()}
    clean_profiles = {}
    for harness, profile in profiles.items():
        if profile is not None and (not isinstance(profile, dict) or set(profile) - {"model", "reasoning_effort"}):
            raise ValueError("Node profile accepts only model and reasoning_effort")
        clean_profiles[harness] = None if profile is None else validate_profile(harness, profile)
    with _locked(c):
        node = c.store.get("nodes", worker_id)
        worker = c.store.get("workers", worker_id) or {}
        if node is None and (worker_id in c.config.get("worker_tokens", {}) or worker):
            node = {"id": worker_id, "created_at": now()}
        if not node:
            raise KeyError("Unknown node")
        if node.get("revoked"):
            raise PermissionError("Revoked node execution settings cannot be changed")
        receipt_key, request = _request(c, "node:" + worker_id, body.get("idempotency_key"), {"modes": clean_modes, "profiles": clean_profiles})
        if request and request["prior"]:
            return deepcopy(request["prior"]["response"])
        overrides = _overrides(node)
        for harness, profile in clean_profiles.items():
            entry = overrides.setdefault(harness, {})
            entry.pop("model", None)
            entry.pop("reasoning_effort", None)
            if profile:
                entry.update(profile)
        for harness, mode in clean_modes.items():
            entry = overrides.setdefault(harness, {})
            if mode is None:
                entry.pop("permission_mode", None)
            else:
                entry["permission_mode"] = mode
        node["execution_profiles"] = {harness: profile for harness, profile in overrides.items() if profile}
        node["execution_profile_updated_at"] = now()
        c.store.put("nodes", node)
        c.store.event("node.execution_updated", {"node_id": worker_id, "harnesses": sorted(set(clean_modes) | set(clean_profiles)), "applies_to": "next_job"})
        public = {"id": worker_id, "machine": worker.get("machine", node.get("machine", worker_id)),
            "enabled": node.get("enabled", True), "online": time.time() - worker.get("last_seen", 0) < 45,
            "status": "disabled" if node.get("enabled") is False else "enabled" if worker else "pending",
            "projects": node.get("projects", c.config.get("worker_projects", {}).get(worker_id, worker.get("projects", []))),
            "harnesses": worker.get("harnesses", []), **node_profiles(c, worker_id)}
        response = {"node": public}
        if receipt_key:
            c.store.set_setting(receipt_key, {"digest": request["digest"], "response": response})
        return response
