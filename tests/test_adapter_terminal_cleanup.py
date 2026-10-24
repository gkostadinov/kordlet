"""A terminal CLI result cannot leave the worker waiting on background tools."""
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import threading
import time
import unittest
from unittest.mock import patch

from swarmhub.adapters import run_harness, run_process


class TerminalCleanupTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(); self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name).resolve()
        self.script = self.root / "fake_cli.py"
        self.script.write_text("""import json, os, pathlib, subprocess, sys, time
sys.stdin.read()
options = {'start_new_session': True} if os.name != 'nt' else {'creationflags': subprocess.CREATE_NEW_PROCESS_GROUP}
child = subprocess.Popen([sys.executable, '-c', 'import time; time.sleep(60)'], **options)
pathlib.Path('child.json').write_text(json.dumps({'pid': child.pid}))
print(json.dumps({'type': 'result', 'subtype': 'success', 'result': 'Exact implementation completed'}), flush=True)
while True: time.sleep(5)
""")
        self.command = [sys.executable, str(self.script)]
        self.addCleanup(self.clean_child)

    def child_pid(self):
        marker = self.root / "child.json"
        return json.loads(marker.read_text())["pid"] if marker.exists() else None

    def running(self, pid):
        if pid is None:
            return False
        if os.name == "nt":
            result = subprocess.run(["tasklist", "/FI", "PID eq " + str(pid), "/FO", "CSV", "/NH"], capture_output=True, text=True)
            return '"' + str(pid) + '"' in result.stdout
        result = subprocess.run(["ps", "-p", str(pid), "-o", "stat="], capture_output=True, text=True)
        return result.returncode == 0 and bool(result.stdout.strip()) and not result.stdout.strip().startswith("Z")

    def clean_child(self):
        pid = self.child_pid()
        if self.running(pid):
            if os.name == "nt":
                subprocess.run(["taskkill", "/PID", str(pid), "/T", "/F"], capture_output=True)
            else:
                try: os.kill(pid, 9)
                except ProcessLookupError: pass

    def run_cli(self, timeout=12, cancelled=None, on_event=None):
        # The fake program is a real child. Only the portable command prefix is
        # substituted; adapter parsing, process groups and cleanup are real.
        with patch("swarmhub.adapters.build_command", return_value=self.command):
            return run_harness("claude", {}, "Fixture", self.root, "implement", timeout,
                               on_event=on_event, cancelled=cancelled)

    def test_final_result_bounds_hanging_cli_and_stops_child_in_separate_group(self):
        started = time.monotonic()
        result = self.run_cli()
        elapsed = time.monotonic() - started
        self.assertTrue(result["ok"], result)
        self.assertEqual(result["summary"], "Exact implementation completed")
        self.assertEqual(result["data"]["completion_cleanup"], "terminal_result")
        self.assertGreaterEqual(elapsed, 3)
        self.assertLess(elapsed, 10)
        self.assertFalse(self.running(self.child_pid()))

    def test_explicit_cancel_after_final_result_always_fails_and_stops_child(self):
        cancel = threading.Event()
        def event(kind, data):
            if kind == "progress" and data.get("event_type") == "result":
                cancel.set()
        result = self.run_cli(cancelled=cancel.is_set, on_event=event)
        self.assertFalse(result["ok"])
        self.assertEqual(result["error"], "cancelled")
        self.assertNotIn("completion_cleanup", result["data"])
        self.assertFalse(self.running(self.child_pid()))

    def test_deadline_before_terminal_grace_always_fails_and_stops_child(self):
        result = self.run_cli(timeout=0.3)
        self.assertFalse(result["ok"])
        self.assertEqual(result["error"], "timeout")
        self.assertFalse(self.running(self.child_pid()))

    def test_trusted_command_without_completed_callback_keeps_timeout_semantics(self):
        result = run_process(self.command, self.root, stdin="Fixture", timeout_s=0.3)
        self.assertEqual(result["error"], "timeout")
        self.assertFalse(self.running(self.child_pid()))

    def test_provider_failure_cannot_be_accepted_as_success_during_cleanup(self):
        self.script.write_text(self.script.read_text().replace("'subtype': 'success'", "'subtype': 'error_during_execution', 'is_error': True"))
        with patch("swarmhub.adapters.TERMINAL_GRACE_SECONDS", 0.2):
            result = self.run_cli()
        self.assertFalse(result["ok"])
        self.assertEqual(result["error"], "agent_failed")
        self.assertFalse(self.running(self.child_pid()))

    @unittest.skipIf(os.name == "nt", "POSIX orphaned process-group regression")
    def test_exited_cli_with_inherited_pipe_holder_is_cleaned_without_waiting_for_deadline(self):
        source = self.script.read_text().replace(
            "options = {'start_new_session': True} if os.name != 'nt' else {'creationflags': subprocess.CREATE_NEW_PROCESS_GROUP}",
            "options = {}")
        self.script.write_text(source.replace("while True: time.sleep(5)", "sys.exit(0)"))
        with patch("swarmhub.adapters.TERMINAL_GRACE_SECONDS", 0.3):
            result = self.run_cli()
        self.assertTrue(result["ok"], result)
        self.assertEqual(result["data"]["completion_cleanup"], "terminal_result")
        self.assertFalse(self.running(self.child_pid()))

    @unittest.skipIf(os.name == "nt", "POSIX ownership-inspection regression")
    def test_missing_ownership_inspection_never_claims_successful_cleanup(self):
        with patch("swarmhub.adapters._posix_processes", return_value=None), \
                patch("swarmhub.adapters.TERMINAL_GRACE_SECONDS", 0.2):
            result = self.run_cli()
        self.assertFalse(result["ok"])
        self.assertEqual(result["error"], "completed_cleanup_failed")

    @unittest.skipIf(os.name == "nt", "POSIX exited-parent pipe-holder regression")
    def test_nonzero_exit_before_cleanup_cannot_be_converted_to_success(self):
        source = self.script.read_text().replace(
            "options = {'start_new_session': True} if os.name != 'nt' else {'creationflags': subprocess.CREATE_NEW_PROCESS_GROUP}",
            "options = {}")
        self.script.write_text(source.replace("while True: time.sleep(5)", "sys.exit(7)"))
        with patch("swarmhub.adapters.TERMINAL_GRACE_SECONDS", 0.3):
            result = self.run_cli()
        self.assertFalse(result["ok"])
        self.assertEqual(result["error"], "exit_7")
        self.assertFalse(self.running(self.child_pid()))


if __name__ == "__main__":
    unittest.main()
