"""Owner-selected harness permissions, separate from immutable stage isolation."""
from __future__ import annotations

from copy import deepcopy


DEFAULT_PERMISSION_MODES = {"codex": "full_access", "claude": "bypass_permissions"}
_MODES = {
    "codex": [
        {"id": "full_access", "label": "Full access", "description": "Run coding commands without the Codex sandbox or approval prompts."},
        {"id": "workspace_write", "label": "Workspace write", "description": "Allow coding changes within the assigned workspace, without approval prompts."},
        {"id": "read_only", "label": "Read only", "description": "Keep coding sessions in the Codex read-only sandbox."},
    ],
    "claude": [
        {"id": "bypass_permissions", "label": "Bypass permissions", "description": "Run coding sessions without Claude permission checks."},
        {"id": "accept_edits", "label": "Accept edits", "description": "Accept source edits using Claude's acceptEdits mode."},
        {"id": "default", "label": "CLI default", "description": "Use the installed Claude CLI's default permission behavior."},
    ],
}


def permission_modes():
    return {harness: {"default": DEFAULT_PERMISSION_MODES[harness], "options": deepcopy(options)}
            for harness, options in _MODES.items()}


def validate_permission_mode(harness, value=None):
    if not isinstance(harness, str) or harness not in _MODES:
        raise ValueError("Unsupported permission harness")
    value = DEFAULT_PERMISSION_MODES[harness] if value is None else value
    if not isinstance(value, str) or value not in {item["id"] for item in _MODES[harness]}:
        raise ValueError("Invalid " + harness + " permission mode; choose " + ", ".join(item["id"] for item in _MODES[harness]))
    return value


def effective_permission_mode(harness, value, stage):
    if not isinstance(harness, str) or harness not in _MODES:
        raise ValueError("Unsupported permission harness")
    # Tool-free private answers always use their strict stage policy, even when
    # normal worker permissions are permissive or misconfigured.
    if stage == "evidence_answer":
        return "read_only" if harness == "codex" else "plan"
    requested = validate_permission_mode(harness, value)
    if stage in {"plan", "review", "answer", "brainstorm"}:
        return "read_only" if harness == "codex" else "plan"
    return requested
