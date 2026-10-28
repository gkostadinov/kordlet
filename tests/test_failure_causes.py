"""Machine and account problems are reported as what they are, so recovery and the board treat them that way."""
import errno
from pathlib import Path
import sys
import tempfile
import unittest
from unittest.mock import patch

from swarmhub.adapters import _diagnostic
from swarmhub.worker import Worker, WorkerError

FULL_DISK = "fatal: cannot create directory at 'scripts/ci/fixtures': No space left on device"


class FailureCauseTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        root = Path(self.temp.name)
        key = root / "worker.key"
        key.write_text("a-private-worker-secret-123456789\n")
        key.chmod(0o600)
        self.worker = Worker({"id": "w", "machine": "mac", "controller": "http://127.0.0.1:1", "token_file": str(key),
                              "state_dir": str(root / "state"), "harnesses": {"codex": {"binary": sys.executable}},
                              "projects": {"demo": {"root": str(root)}}})

    def test_claude_session_limit_is_a_quota_failure(self):
        found = _diagnostic("You've hit your session limit · resets 4:50am (Europe/Sofia)", source="result")
        self.assertEqual(found["category"], "quota")

    def test_full_disk_during_git_is_a_runtime_failure(self):
        def git(command, cwd, **options):
            options["on_line"]("stderr", FULL_DISK)
            return {"returncode": 128, "error": None}
        with patch("swarmhub.worker.run_process", side_effect=git), self.assertRaises(WorkerError) as caught:
            self.worker._git(Path(self.temp.name), "worktree", "add", "x")
        self.assertEqual((caught.exception.reason, caught.exception.category), ("disk_full", "runtime"))
        self.assertIn("out of disk space", str(caught.exception))
        failure = self.worker._failure_result(caught.exception)["data"]["failure"]
        self.assertEqual((failure["category"], failure["reason"]), ("runtime", "disk_full"))

    def test_full_disk_os_error_is_a_runtime_failure(self):
        failure = self.worker._failure_result(OSError(errno.ENOSPC, "No space left on device"))["data"]["failure"]
        self.assertEqual((failure["category"], failure["reason"]), ("runtime", "disk_full"))


if __name__ == "__main__":
    unittest.main()
