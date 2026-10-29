"""Relocated source checkouts retain trusted logical command enrollment."""
import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

from swarmhub.adapters import build_command
from swarmhub.config import ConfigError, load
from swarmhub.worker import Worker, WorkerError


class WorkerPathTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.repo = self.root / "Development source"
        self.repo.mkdir()
        self.git("init", "-b", "main")
        self.git("config", "user.name", "Fixture")
        self.git("config", "user.email", "fixture@localhost")
        (self.repo / "value.txt").write_text("expected source")
        self.git("add", ".")
        self.git("commit", "-m", "Fixture source")
        self.base = self.git("rev-parse", "HEAD")
        self.key = self.root / "worker.key"
        self.key.write_text("private-fixture-worker-key-1234567890")
        self.key.chmod(0o600)
        self.worktrees = self.root / "Development" / "Kordlet Worktrees"
        self.marker = self.root / "trusted-command-executed.txt"
        private_adapters = self.root / "Private adapters"
        private_adapters.mkdir()
        self.adapter = private_adapters / "verify source.py"
        self.adapter.write_text("from pathlib import Path\nassert Path('value.txt').read_text()=='expected source'\n"
                                "Path(" + repr(str(self.marker)) + ").write_text('executed')\nprint('Trusted fixture passed')\n")

    def git(self, *args):
        result = subprocess.run(["git", "-C", str(self.repo), *args], capture_output=True, text=True)
        if result.returncode:
            raise AssertionError(result.stderr)
        return result.stdout.strip()

    def config(self):
        return {"id": "worker", "machine": "fixture", "controller": "http://127.0.0.1:1",
                "token_file": str(self.key), "state_dir": str(self.root / "Private state"),
                "worktree_dir": str(self.worktrees), "harnesses": {"codex": {"binary": sys.executable}},
                "projects": {"demo": {"root": str(self.repo), "test_commands": [["@adapter:verify-source"]],
                                      "command_adapters": {"verify-source": ["@python", str(self.adapter)]}}}}

    def job(self):
        return {"id": "job-test", "run_id": "run-test", "project": "demo", "stage": "test", "attempt": 1,
                "lease_token": "fixture-lease-token-1234567890", "workspace": {"base_commit": self.base, "bundles": []},
                "project_config": {"test_commands": [["@adapter:verify-source"]]}}

    def test_relocated_workspace_inherits_source_permissions_and_keeps_state_private(self):
        worker = Worker(self.config())
        original = Path.mkdir
        directories = []
        def mkdir(path, *args, **kwargs):
            if path == self.worktrees.resolve() / "demo" / "run-test":
                directories.append((args, kwargs))
            return original(path, *args, **kwargs)
        with patch.object(Path, "mkdir", new=mkdir):
            result = worker.execute(self.job())
        self.assertTrue(result["ok"], result)
        self.assertTrue(self.marker.is_file())
        self.assertFalse((self.worktrees / "demo/run-test/job-test-attempt-1").exists())  # a reported test stage keeps no checkout
        self.assertFalse((worker.state / "worktrees").exists())
        self.assertTrue(worker.receipts.is_relative_to(worker.state))
        self.assertTrue((worker.state / "evidence").is_dir())
        self.assertTrue(directories)
        # Path.mkdir may recurse internally while creating missing parents.
        # Every actual source creation must retain default inherited permissions.
        self.assertTrue(all(kwargs.get("mode", args[0] if args else 0o777) == 0o777
                            for args, kwargs in directories))
        command = build_command("codex", {"binary": sys.executable, "permission_mode": "workspace_write"}, self.worktrees, "implement")
        self.assertIn("workspace-write", command)
        self.assertNotIn("danger-full-access", command)

    def test_adapter_execution_preserves_logical_receipt_and_ignores_remote_registry(self):
        worker = Worker(self.config())
        job = self.job()
        job["project_config"]["command_adapters"] = {"verify-source": ["untrusted-remote-program"]}
        result = worker.execute(job)
        self.assertTrue(result["ok"], result)
        self.assertEqual(result["data"]["commands"][0]["argv"], ["@adapter:verify-source"])
        self.assertNotIn(str(self.adapter), json.dumps(result))
        self.assertEqual(self.marker.read_text(), "executed")

    def test_adapter_requires_exact_local_and_controller_logical_command(self):
        worker = Worker(self.config())
        job = self.job()
        job["project_config"]["test_commands"] = [["@adapter:another-adapter"]]
        result = worker.execute(job)
        self.assertFalse(result["ok"])
        self.assertFalse(self.marker.exists())
        self.assertIn("exactly match", result["summary"])

    def test_adapter_rejects_dynamic_arguments_missing_names_and_recursion(self):
        worker = Worker(self.config())
        local = worker.projects["demo"]
        for argv in (["@adapter:verify-source", "task-supplied-argument"], ["@adapter:missing"], ["@adapter:../bad"], ["@unknown"]):
            with self.subTest(argv=argv), self.assertRaises((WorkerError, ConfigError)):
                worker._resolve_command(argv, local)
        for registry in ({"bad name": ["@python", str(self.adapter)]}, {"recursive": ["@adapter:recursive"]},
                         {"bad": "shell command string"}, []):
            config = self.config()
            config["projects"]["demo"]["command_adapters"] = registry
            with self.subTest(registry=registry), self.assertRaises(ConfigError):
                Worker(config)
        self.assertFalse(self.marker.exists())

    def test_relative_config_worktree_path_is_resolved_without_relocating_state(self):
        private = self.root / "Config directory"
        private.mkdir()
        config = self.config()
        config["state_dir"] = "state"
        config["worktree_dir"] = "../Development/Kordlet Worktrees"
        path = private / "worker.json"
        path.write_text(json.dumps(config))
        loaded = load(str(path), "worker")
        self.assertEqual(Path(loaded["worktree_dir"]), self.worktrees.resolve())
        self.assertEqual(Path(loaded["state_dir"]), (private / "state").resolve())
        self.assertEqual(Worker(loaded).worktrees, self.worktrees.resolve())


if __name__ == "__main__":
    unittest.main()
