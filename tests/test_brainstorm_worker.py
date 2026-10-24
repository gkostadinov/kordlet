"""Brainstorming can inspect source but cannot inherit coding or integration tools."""
import json
from pathlib import Path
import subprocess
import sys
import unittest
from unittest.mock import patch

from swarmhub.adapters import BRAINSTORM_CODEX_FEATURES, _brainstorm_capabilities, build_command
from swarmhub.worker_modes import effective_permission_mode
from tests import test_worker as worker_fixtures


class BrainstormIsolationTests(unittest.TestCase):
    def command(self, harness, **settings):
        with patch("swarmhub.adapters._brainstorm_capabilities", return_value=True):
            return build_command(harness, {"binary": sys.executable, **settings}, Path("/assigned-source"), "brainstorm")

    def test_codex_isolates_global_integrations_and_retains_read_only_source_shell_and_host(self):
        command = self.command("codex", permission_mode="full_access")
        self.assertEqual(effective_permission_mode("codex", "full_access", "brainstorm"), "read_only")
        self.assertEqual(command[command.index("--sandbox") + 1], "read-only")
        self.assertNotIn("--dangerously-bypass-approvals-and-sandbox", command)
        for flag in ("--ignore-user-config", "--strict-config", "mcp_servers={}"):
            self.assertIn(flag, command)
        self.assertNotIn("--ignore-rules", command, "Repository instructions remain readable")
        disabled = [command[i + 1] for i, flag in enumerate(command[:-1]) if flag == "--disable"]
        self.assertEqual(disabled, list(BRAINSTORM_CODEX_FEATURES))
        for needed in ("code_mode_host", "shell_tool", "unified_exec"):
            self.assertNotIn(needed, disabled)
        for forbidden in ("multi_agent", "plugins", "hooks", "apps", "browser_use", "goals"):
            self.assertIn(forbidden, disabled)
        self.assertNotIn("--ephemeral", command, "Normal provider session IDs remain truthful")

    def test_claude_only_has_read_grep_glob_and_no_global_mcp_browser_or_commands(self):
        command = self.command("claude", permission_mode="bypass_permissions", allowed_tools=["Bash", "Write", "Agent"])
        self.assertEqual(command[command.index("--permission-mode") + 1], "plan")
        self.assertEqual(command[command.index("--tools") + 1], "Read,Grep,Glob")
        self.assertEqual(command[command.index("--allowedTools") + 1], "Read,Grep,Glob")
        for flag in ("--strict-mcp-config", "--safe-mode", "--restricted", "--no-chrome", "--disable-slash-commands", '{"mcpServers":{}}'):
            self.assertIn(flag, command)
        self.assertNotIn("bypassPermissions", command)
        self.assertNotIn("--no-session-persistence", command)

    def test_missing_cli_isolation_or_extra_arguments_fail_before_model_start(self):
        _brainstorm_capabilities.cache_clear()
        with patch("swarmhub.adapters.subprocess.run", return_value=subprocess.CompletedProcess([], 0, "--tools", "")):
            with self.assertRaises(ValueError): _brainstorm_capabilities("claude", sys.executable, 12345)
        with self.assertRaises(ValueError): self.command("codex", args=["--enable", "multi_agent"])


class BrainstormWorkerTests(unittest.TestCase):
    def setUp(self):
        self.fixture = worker_fixtures.WorkerTests(); self.fixture.setUp(); self.addCleanup(self.fixture.tearDown)
        self.worker = self.fixture.worker(evidence_globs=["*.json"], auto_install_dependencies=True)

    def job(self, name="job-brain"):
        return self.fixture.job(name, "brainstorm")

    def test_read_only_brain_round_returns_exact_git_and_does_not_run_commands_install_or_gather(self):
        answer = {"summary": "A read-only proposal", "questions": [], "plan": {"summary": "Plan", "tasks": []}}
        with patch("swarmhub.worker.run_harness", return_value={"ok": True, "summary": json.dumps(answer), "data": {}}) as provider, \
             patch.object(self.worker, "_command_stage") as command, patch.object(self.worker, "_prepare_dependencies") as install, \
             patch.object(self.worker, "_gather_evidence") as gather, patch.object(self.worker, "_upload_bundle") as bundle:
            result = self.worker.execute(self.job())
        self.assertTrue(result["ok"], result)
        self.assertEqual(result["data"]["git"], {"base_commit": self.fixture.base, "head": self.fixture.base})
        self.assertNotIn("artifacts", result)
        command.assert_not_called(); install.assert_not_called(); gather.assert_not_called(); bundle.assert_not_called()
        settings, prompt, stage = provider.call_args.args[1], provider.call_args.args[2], provider.call_args.args[4]
        self.assertEqual(stage, "brainstorm")
        self.assertNotIn("_job_env", settings); self.assertNotIn("_runtime_path", settings)
        self.assertIn("single selected planning brain", prompt)
        self.assertIn("subagents", prompt); self.assertIn("Add to To do", prompt)

    def test_provider_source_or_head_write_is_rejected(self):
        def write(*args):
            (args[3] / "unexpected.txt").write_text("Forbidden source change")
            return {"ok": True, "summary": "Proposal", "data": {}}
        with patch("swarmhub.worker.run_harness", side_effect=write): result = self.worker.execute(self.job("job-write"))
        self.assertEqual(result["error"], "readonly_modified")
        def commit(*args):
            self.fixture.git(args[3], "commit", "--allow-empty", "-m", "Forbidden HEAD change")
            return {"ok": True, "summary": "Proposal", "data": {}}
        with patch("swarmhub.worker.run_harness", side_effect=commit): result = self.worker.execute(self.job("job-head"))
        self.assertEqual(result["error"], "readonly_modified")
        self.assertEqual(self.fixture.git(self.fixture.repo, "rev-parse", "HEAD"), self.fixture.base)

    def test_missing_or_malformed_merged_prerequisite_stops_before_worktree_and_provider(self):
        self.fixture.git(self.fixture.repo, "commit", "--allow-empty", "-m", "Later merged prerequisite")
        later = self.fixture.git(self.fixture.repo, "rev-parse", "HEAD")
        for index, required in enumerate(([later], ["--bad"], [self.fixture.base] * 13)):
            job = self.job("job-ancestor-" + str(index)); job["workspace"]["required_ancestor_commits"] = required
            with patch("swarmhub.worker.run_harness") as provider: result = self.worker.execute(job)
            self.assertFalse(result["ok"]); provider.assert_not_called()
            path = self.worker.worktrees / "demo" / "run-test" / self.worker._attempt_name(job)
            self.assertFalse(path.exists())
        job = self.job("job-known-ancestor"); job["workspace"]["required_ancestor_commits"] = [self.fixture.base]
        with patch("swarmhub.worker.run_harness", return_value={"ok": True, "summary": "Proposal", "data": {}}):
            self.assertTrue(self.worker.execute(job)["ok"])


if __name__ == "__main__": unittest.main()
