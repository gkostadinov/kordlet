"""Local resume metadata never fabricates remote availability or persistence."""
import json
from pathlib import Path
import shlex
import tempfile
import unittest
from unittest.mock import patch

from swarmhub.adapters import run_harness
from swarmhub.session_links import command_persistent, session_record


class SessionLinksTests(unittest.TestCase):
    def record(self, **fields):
        args = {"harness": "codex", "session_id": "019abc-def", "cwd": "/worktrees/task",
                "machine": "linux-node", "worker": "worker-one", "stage": "implement", "persistent": True}
        args.update(fields)
        return session_record(**args)

    def test_posix_resume_quoting_preserves_actual_path_and_machine(self):
        cwd = "/worktrees/task 'quotes' $(touch /tmp/never); x"
        value = self.record(cwd=cwd)
        self.assertEqual(value["machine"], "linux-node")
        self.assertEqual(value["worker_id"], "worker-one")
        self.assertEqual(value["cwd"], cwd)
        self.assertEqual(value["resume_argv"], ["codex", "resume", "019abc-def"])
        self.assertEqual(shlex.split(value["copy_command"]), ["cd", "--", cwd, "&&", "codex", "resume", "019abc-def"])
        self.assertNotIn("codex://", json.dumps(value))
        self.assertIn("not automatically", value["desktop_hint"])

    def test_windows_copy_command_is_powershell_literal_not_cmd_escaping(self):
        cwd = "C:\\Worktrees\\task's [1] & $thing"
        value = self.record(cwd=cwd, harness="claude", machine="windows-node")
        self.assertEqual(value["shell"], "powershell")
        self.assertEqual(value["copy_command"], "Set-Location -LiteralPath 'C:\\Worktrees\\task''s [1] & $thing'; if ($?) { & 'claude' '--resume' '019abc-def' }")
        self.assertEqual(value["resume_argv"], ["claude", "--resume", "019abc-def"])
        self.assertIn("separate lists", value["desktop_hint"])
        self.assertIn("/resume", value["desktop_hint"])

    def test_ephemeral_and_evidence_sessions_have_no_resume_command(self):
        for fields in ({"persistent": False}, {"stage": "evidence_answer", "persistent": False}):
            with self.subTest(fields=fields):
                value = self.record(**fields)
                self.assertFalse(value["resumable"])
                self.assertEqual(value["resume_argv"], [])
                self.assertIsNone(value["copy_command"])

    def test_rejects_unbounded_ids_relative_paths_controls_and_platform_mismatch(self):
        for fields in ({"session_id": "--last"}, {"session_id": "x;echo secret"}, {"session_id": "x" * 161},
                       {"cwd": "relative/worktree"}, {"cwd": "/work\ncommand"}, {"persistent": 1},
                       {"platform": "windows"}, {"machine": "user@host:22"}):
            with self.subTest(fields=fields), self.assertRaises(ValueError):
                self.record(**fields)

    def test_actual_invocation_not_stage_assumption_controls_persistence(self):
        self.assertTrue(command_persistent("codex", ["/bin/codex", "exec", "--json", "-"]))
        self.assertFalse(command_persistent("codex", ["/bin/codex", "exec", "--ephemeral", "-"]))
        self.assertFalse(command_persistent("codex", ["/bin/codex", "exec", "--ephemeral=true", "-"]))
        self.assertTrue(command_persistent("claude", ["/bin/claude", "-p"]))
        self.assertFalse(command_persistent("claude", ["/bin/claude", "-p", "--no-session-persistence"]))


class AdapterPersistenceTests(unittest.TestCase):
    def fake_process(self, harness, session="019abc-def"):
        def run(argv, cwd, **options):
            events = ([{"type": "thread.started", "thread_id": session},
                       {"type": "item.completed", "item": {"type": "agent_message", "text": "done"}},
                       {"type": "turn.completed"}] if harness == "codex" else
                      [{"type": "system", "subtype": "init", "session_id": session},
                       {"type": "result", "subtype": "success", "result": "done", "session_id": session}])
            for event in events:
                options["on_line"]("stdout", json.dumps(event))
            return {"returncode": 0, "error": None, "duration_s": .1}
        return run

    def test_enrollment_ephemeral_args_are_reported_without_changing_command(self):
        for harness, flag in (("codex", "--ephemeral"), ("claude", "--no-session-persistence")):
            with self.subTest(harness=harness), tempfile.TemporaryDirectory() as directory:
                for args, expected in (([], True), ([flag], False)):
                    with patch("swarmhub.adapters.resolve_binary", return_value="/local/" + harness), patch("swarmhub.adapters.run_process", side_effect=self.fake_process(harness)) as process:
                        result = run_harness(harness, {"args": args}, "request", Path(directory), "implement")
                    self.assertTrue(result["ok"])
                    self.assertIs(result["session_persistent"], expected)
                    self.assertEqual(result["session_id"], "019abc-def")
                    self.assertEqual(flag in process.call_args.args[0], not expected)

    def test_evidence_is_not_saved_and_invalid_provider_id_is_never_published(self):
        with tempfile.TemporaryDirectory() as directory:
            for harness in ("codex", "claude"):
                with patch("swarmhub.adapters.resolve_binary", return_value="/local/" + harness), patch("swarmhub.adapters.evidence_supported", return_value=True), patch("swarmhub.adapters.run_process", side_effect=self.fake_process(harness)):
                    result = run_harness(harness, {}, "request", Path(directory), "evidence_answer")
                self.assertFalse(result["session_persistent"])
            events = []
            with patch("swarmhub.adapters.resolve_binary", return_value="/local/codex"), patch("swarmhub.adapters.run_process", side_effect=self.fake_process("codex", "--last;NEVER_PUBLISH")):
                result = run_harness("codex", {}, "request", Path(directory), "plan", on_event=lambda kind, body: events.append((kind, body)))
            self.assertIsNone(result["session_id"])
            self.assertNotIn("NEVER_PUBLISH", json.dumps(result) + json.dumps(events))

    def test_process_start_failure_is_not_claimed_persistent(self):
        with patch("swarmhub.adapters.build_command", side_effect=ValueError("Unavailable executor")):
            result = run_harness("codex", {}, "request", Path("/temporary/worktree"), "plan")
        self.assertFalse(result["session_persistent"])
        self.assertFalse(result["ok"])


if __name__ == "__main__":
    unittest.main()
