"""Truthful local harness resume metadata, with no invented desktop URL scheme."""
from __future__ import annotations

from pathlib import PurePosixPath, PureWindowsPath
import re
import shlex

from .config import identifier


def valid_session_id(value):
    return isinstance(value, str) and re.fullmatch(r"[A-Za-z0-9][A-Za-z0-9_.:-]{0,159}", value) is not None


def command_persistent(harness, argv):
    """Use the actual invocation, including enrollment args and isolation flags.

    This records the requested CLI persistence policy, not proof that the local
    history will exist forever or be shared with a different user/machine.
    """
    if harness not in {"codex", "claude"} or not isinstance(argv, list) or not argv or any(not isinstance(value, str) for value in argv):
        raise ValueError("Invalid harness invocation")
    flag = "--ephemeral" if harness == "codex" else "--no-session-persistence"
    return not any(value == flag or value.startswith(flag + "=") for value in argv[1:])


def _ps_quote(value):
    return "'" + value.replace("'", "''") + "'"


def session_record(harness, session_id, cwd, machine, worker, stage, persistent, *, platform=None):
    """Build copyable instructions for the original worker's user and worktree.

    This function never starts a CLI, opens an app, inspects saved transcripts or
    makes a session appear on another device. Call it with the worker's actual
    trusted cwd rather than a model-reported path.
    """
    if harness not in {"codex", "claude"} or not valid_session_id(session_id):
        raise ValueError("Invalid harness session ID")
    if not isinstance(persistent, bool):
        raise ValueError("Session persistence must be explicit")
    machine = identifier(machine, "session machine")
    worker = identifier(worker, "session worker")
    stage = identifier(stage, "session stage")
    cwd = str(cwd)
    if not 1 <= len(cwd) <= 4096 or any(ord(char) < 32 or ord(char) == 127 for char in cwd):
        raise ValueError("Invalid session working directory")
    windows_path = PureWindowsPath(cwd).is_absolute()
    if not windows_path and not PurePosixPath(cwd).is_absolute():
        raise ValueError("Session working directory must be absolute on its worker")
    if platform is None:
        windows = windows_path
    elif platform in {"windows", "win32", "nt"}:
        windows = True
    elif platform in {"posix", "linux", "darwin", "macos"}:
        windows = False
    else:
        raise ValueError("Unknown session platform")
    if windows != windows_path:
        raise ValueError("Session platform does not match the worker's directory")
    resumable = persistent and stage != "evidence_answer"
    record = {"harness": harness, "id": session_id, "session_id": session_id, "cwd": cwd,
              "machine": machine, "worker_id": worker, "stage": stage, "persistent": persistent,
              "resumable": resumable, "resume_argv": [], "copy_command": None,
              "shell": "powershell" if windows else "posix"}
    if not resumable:
        record["desktop_hint"] = "This context-only session was not saved for resuming." if stage == "evidence_answer" else "This harness invocation disabled saved sessions; no resume command is available."
        return record
    argv = ["codex", "resume", session_id] if harness == "codex" else ["claude", "--resume", session_id]
    record["resume_argv"] = argv
    if windows:
        record["copy_command"] = "Set-Location -LiteralPath " + _ps_quote(cwd) + "; if ($?) { & " + " ".join(_ps_quote(value) for value in argv) + " }"
    else:
        record["copy_command"] = "cd -- " + shlex.quote(cwd) + " && " + shlex.join(argv)
    if harness == "codex":
        record["desktop_hint"] = "Resume this saved session on " + machine + " using the same local user and Codex history. Its worktree belongs to that machine; it is not automatically a chat on another device."
        record["documentation_url"] = "https://learn.chatgpt.com/docs/developer-commands?surface=cli"
    else:
        record["desktop_hint"] = "Resume on " + machine + " as the same local user. Claude CLI and Desktop keep separate lists; a supported local Desktop can import the saved CLI session with /resume."
        record["documentation_url"] = "https://code.claude.com/docs/en/desktop#coming-from-the-cli"
    return record
