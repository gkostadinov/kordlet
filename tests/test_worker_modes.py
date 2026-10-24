"""Owner coding permissions never relax stage-specific evidence isolation."""
from copy import deepcopy
import json
from pathlib import Path
import unittest
from unittest.mock import patch

from swarmhub.adapters import build_command, run_harness
from swarmhub.worker_modes import (DEFAULT_PERMISSION_MODES, effective_permission_mode,
                                   permission_modes, validate_permission_mode)


class WorkerModeTests(unittest.TestCase):
    def command(self, harness, mode=None, stage="implement", args=None):
        settings = {}
        if mode is not None:
            settings["permission_mode"] = mode
        if args is not None:
            settings["args"] = args
        with patch("swarmhub.adapters.resolve_binary", return_value="/trusted/" + harness):
            return build_command(harness, settings, Path("/assigned/work tree"), stage)

    def test_defaults_and_labels_are_normalized_and_copies_cannot_change_policy(self):
        self.assertEqual(DEFAULT_PERMISSION_MODES, {"codex": "full_access", "claude": "bypass_permissions"})
        modes = permission_modes()
        self.assertEqual(modes["codex"]["default"], "full_access")
        self.assertEqual([item["id"] for item in modes["claude"]["options"]], ["bypass_permissions", "accept_edits", "default"])
        modes["codex"]["options"][0]["id"] = "changed"
        self.assertEqual(permission_modes()["codex"]["options"][0]["id"], "full_access")
        for harness in ("codex", "claude"):
            self.assertEqual(validate_permission_mode(harness), DEFAULT_PERMISSION_MODES[harness])
        for harness, value in (("codex", "bypass_permissions"), ("claude", "full_access"), ("codex", {}), ("unsupported", None)):
            with self.subTest(harness=harness, value=value), self.assertRaises(ValueError):
                validate_permission_mode(harness, value)

    def test_default_codex_full_access_has_one_policy_without_conflicting_sandbox_flags(self):
        command = self.command("codex")
        self.assertEqual(command.count("--dangerously-bypass-approvals-and-sandbox"), 1)
        self.assertNotIn("--sandbox", command)
        self.assertNotIn('approval_policy="never"', command)
        self.assertEqual(command[command.index("-C") + 1], "/assigned/work tree")
        for mode, sandbox in (("workspace_write", "workspace-write"), ("read_only", "read-only")):
            command = self.command("codex", mode)
            self.assertNotIn("--dangerously-bypass-approvals-and-sandbox", command)
            self.assertEqual(command[command.index("--sandbox") + 1], sandbox)
            self.assertEqual(command.count("--sandbox"), 1)
            self.assertEqual(command.count('approval_policy="never"'), 1)

    def test_claude_modes_use_actual_cli_flag_and_default_is_inherited(self):
        command = self.command("claude")
        self.assertEqual(command[command.index("--permission-mode") + 1], "bypassPermissions")
        command = self.command("claude", "accept_edits")
        self.assertEqual(command[command.index("--permission-mode") + 1], "acceptEdits")
        command = self.command("claude", "default")
        self.assertNotIn("--permission-mode", command)
        self.assertNotIn("--dangerously-skip-permissions", command)

    def test_plan_review_and_source_answers_preserve_read_only_stage_policy(self):
        for harness in ("codex", "claude"):
            for stage in ("plan", "review", "answer"):
                with self.subTest(harness=harness, stage=stage):
                    command = self.command(harness, stage=stage)
                    self.assertFalse(any("bypass" in value or "danger" in value for value in command))
                    if harness == "codex":
                        self.assertEqual(command[command.index("--sandbox") + 1], "read-only")
                    else:
                        self.assertEqual(command[command.index("--permission-mode") + 1], "plan")
                        self.assertEqual(command[command.index("--tools") + 1], "Read,Grep,Glob")

    def test_evidence_ignores_normal_mode_even_invalid_but_keeps_strict_tool_free_flags(self):
        for harness in ("codex", "claude"):
            for mode in (DEFAULT_PERMISSION_MODES[harness], "invalid-mode", {"untrusted": "value"}):
                with self.subTest(harness=harness, mode=mode), patch("swarmhub.adapters.evidence_supported", return_value=True):
                    command = self.command(harness, mode, "evidence_answer")
                    self.assertFalse(any("bypass" in value or "danger" in value for value in command))
                    if harness == "codex":
                        self.assertEqual(command[command.index("--sandbox") + 1], "read-only")
                        self.assertIn("--ephemeral", command)
                        self.assertIn("--ignore-user-config", command)
                    else:
                        self.assertEqual(command[command.index("--permission-mode") + 1], "plan")
                        self.assertEqual(command[command.index("--tools") + 1], "")
                        self.assertIn("--no-session-persistence", command)
                        self.assertIn("--restricted", command)

    def test_permission_flags_in_enrollment_args_fail_before_process_without_stacking(self):
        conflicts = (["--full-auto"], ["--sandbox", "workspace-write"], ["-sread-only"], ["-aon-request"],
                     ["--ask-for-approval=never"], ["-capproval_policy=never"], ["-C/another/root"],
                     ["--permission-mode=bypassPermissions"], ["--dangerously-skip-permissions"])
        for args in conflicts:
            with self.subTest(args=args), self.assertRaisesRegex(ValueError, "permission_mode"):
                self.command("codex", args=args)
        command = self.command("codex", "workspace_write", args=["--ephemeral"])
        self.assertIn("--ephemeral", command)
        command = self.command("claude", "accept_edits", args=["--max-turns", "4"])
        self.assertEqual(command[-2:], ["--max-turns", "4"])

    def test_adapter_reports_effective_policy_without_mutating_job_settings(self):
        settings = {"permission_mode": "full_access", "model": "owner-pinned-model"}
        original = deepcopy(settings)
        def process(argv, cwd, **options):
            for event in ({"type": "thread.started", "thread_id": "saved-session"},
                          {"type": "item.completed", "item": {"type": "agent_message", "text": "done"}},
                          {"type": "turn.completed"}):
                options["on_line"]("stdout", json.dumps(event))
            return {"returncode": 0, "error": None, "duration_s": .1}
        with patch("swarmhub.adapters.resolve_binary", return_value="/trusted/codex"), patch("swarmhub.adapters.run_process", side_effect=process):
            result = run_harness("codex", settings, "A bounded job", Path("/assigned/worktree"), "review")
        self.assertTrue(result["ok"])
        self.assertEqual(result["data"]["requested_permission_mode"], "full_access")
        self.assertEqual(result["data"]["permission_mode"], "read_only")
        self.assertEqual(settings, original)

    def test_runtime_policy_change_during_job_cannot_rewrite_its_permission_receipt(self):
        settings = {"permission_mode": "full_access"}
        def process(argv, cwd, **options):
            self.assertIn("--dangerously-bypass-approvals-and-sandbox", argv)
            settings["permission_mode"] = "read_only"
            for event in ({"type": "item.completed", "item": {"type": "agent_message", "text": "done"}}, {"type": "turn.completed"}):
                options["on_line"]("stdout", json.dumps(event))
            return {"returncode": 0, "error": None, "duration_s": .1}
        with patch("swarmhub.adapters.resolve_binary", return_value="/trusted/codex"), patch("swarmhub.adapters.run_process", side_effect=process):
            result = run_harness("codex", settings, "A bounded job", Path("/assigned/worktree"), "implement")
        self.assertEqual(settings["permission_mode"], "read_only")
        self.assertEqual(result["data"]["permission_mode"], "full_access")
        self.assertEqual(result["data"]["requested_permission_mode"], "full_access")


if __name__ == "__main__":
    unittest.main()
