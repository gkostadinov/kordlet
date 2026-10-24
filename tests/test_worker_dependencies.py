"""Actual offline npm fixture: bootstrap fixes a fresh isolated checkout."""
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

from swarmhub.worker import Worker


class WorkerDependencyTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(); self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name).resolve(); self.repo = self.root / "original"; self.repo.mkdir()
        self.git(self.repo, "init", "-b", "main"); self.git(self.repo, "config", "user.name", "Fixture")
        self.git(self.repo, "config", "user.email", "fixture@localhost")
        package = self.repo / "apps/desktop"; fixture = package / "tools/fixture"; fixture.mkdir(parents=True)
        self.outside = self.root / "must-not-run-postinstall"
        postinstall = "node -e " + json.dumps("require('fs').writeFileSync(" + json.dumps(str(self.outside)) + ", 'bad')")
        (fixture / "package.json").write_text(json.dumps({"name": "kordlet-local-checker", "version": "1.0.0",
            "bin": {"kordlet-local-checker": "check.js"}, "scripts": {"postinstall": postinstall}}))
        script = fixture / "check.js"; script.write_text("#!/usr/bin/env node\nconsole.log('LOCAL_DECLARED_DEPENDENCIES_READY')\n"); script.chmod(0o755)
        (package / "package.json").write_text(json.dumps({"name": "offline-fixture", "version": "1.0.0",
            "devDependencies": {"kordlet-local-checker": "file:tools/fixture"}, "scripts": {"check": "kordlet-local-checker", "postinstall": postinstall}}))
        (package / "package-lock.json").write_text(json.dumps({"name": "offline-fixture", "version": "1.0.0", "lockfileVersion": 3,
            "requires": True, "packages": {"": {"name": "offline-fixture", "version": "1.0.0", "devDependencies": {"kordlet-local-checker": "file:tools/fixture"}},
            "node_modules/kordlet-local-checker": {"resolved": "tools/fixture", "link": True},
            "tools/fixture": {"name": "kordlet-local-checker", "version": "1.0.0", "dev": True, "bin": {"kordlet-local-checker": "check.js"}}}}))
        self.git(self.repo, "add", "."); self.git(self.repo, "commit", "-m", "Offline declared dependency fixture")
        self.base = self.git(self.repo, "rev-parse", "HEAD")
        key = self.root / "worker.key"; key.write_text("private-fixture-worker-key-1234567890"); key.chmod(0o600)
        self.commands = [["npm", "--prefix", "apps/desktop", "run", "check"]]
        self.worker = Worker({"id": "worker", "machine": "fixture", "controller": "http://127.0.0.1:1", "token_file": str(key),
            "state_dir": str(self.root / "state"), "harnesses": {"codex": {"binary": sys.executable}},
            "projects": {"fixture": {"root": str(self.repo), "test_commands": self.commands, "auto_install_dependencies": True}}})

    @staticmethod
    def git(root, *args):
        process = subprocess.run(["git", "-C", str(root), *args], text=True, capture_output=True)
        if process.returncode: raise AssertionError(process.stderr[:500])
        return process.stdout.strip()

    def job(self, stage, enabled=True):
        return {"id": "job-" + stage, "run_id": "run-fixture", "project": "fixture", "stage": stage, "harness": "codex", "prompt": "Approved fixture only",
            "lease_token": "private-fixture-lease-token-123456", "workspace": {"base_commit": self.base, "bundles": [], "expected_commit": None},
            "project_config": {"test_commands": self.commands, "auto_install_dependencies": enabled}}

    @unittest.skipUnless(shutil.which("npm") and shutil.which("node"), "Node/npm unavailable for offline fixture")
    def test_actual_npm_ci_then_trusted_check_passes_with_original_untouched_and_hooks_disabled(self):
        before = (self.repo / "apps/desktop/package-lock.json").read_bytes()
        result = self.worker.execute(self.job("test"))
        self.assertTrue(result["ok"], result.get("summary"))
        self.assertEqual(result["data"]["commands"][0]["argv"], self.commands[0])
        self.assertEqual(result["data"]["dependencies"]["packages"][0]["status"], "installed")
        self.assertEqual(result["data"]["git"]["head"], self.base)
        self.assertEqual((self.repo / "apps/desktop/package-lock.json").read_bytes(), before)
        self.assertFalse((self.repo / "apps/desktop/node_modules").exists())
        self.assertFalse(self.outside.exists())
        self.assertEqual(self.git(self.repo, "status", "--porcelain"), "")

    @unittest.skipUnless(shutil.which("npm") and shutil.which("node"), "Node/npm unavailable for offline fixture")
    def test_implementation_receives_dependencies_but_never_commits_generated_node_modules(self):
        def harness(*args):
            self.assertTrue((args[3] / "apps/desktop/node_modules/kordlet-local-checker").exists())
            return {"ok": True, "summary": "Declared fixture inspected", "data": {}}
        with patch("swarmhub.worker.run_harness", side_effect=harness):
            result = self.worker.execute(self.job("implement"))
        self.assertTrue(result["ok"], result.get("summary"))
        self.assertEqual(result["data"]["git"]["head"], self.base)
        self.assertFalse(self.outside.exists())

    def test_plan_review_and_answers_never_bootstrap_dependencies(self):
        for stage in ("plan", "review", "answer"):
            with self.subTest(stage=stage), patch("swarmhub.worker.run_harness", return_value={"ok": True, "summary": "Read-only fixture", "data": {}}), \
                 patch("swarmhub.dependencies.prepare", side_effect=AssertionError("Read-only roles must not install")):
                self.assertTrue(self.worker.execute(self.job(stage))["ok"])

    def test_missing_trusted_executable_has_explicit_dependency_diagnostic(self):
        self.worker.projects["fixture"]["test_commands"] = [["kordlet-fixture-missing-executable"]]
        job = self.job("test", enabled=False)
        job["project_config"]["test_commands"] = [["kordlet-fixture-missing-executable"]]
        result = self.worker.execute(job)
        self.assertFalse(result["ok"])
        self.assertEqual(result["error"], "dependency_tool_missing")
        self.assertEqual(result["data"]["commands"][0]["returncode"], 127)
        self.assertEqual(result["data"]["failure"]["category"], "dependency")

    def test_controller_flag_cannot_override_missing_local_opt_in(self):
        self.worker.projects["fixture"]["auto_install_dependencies"] = False
        with patch("swarmhub.dependencies.prepare", side_effect=AssertionError("No installation authorization")):
            result = self.worker.execute(self.job("test"))
        self.assertFalse(result["ok"])
        self.assertEqual(result["error"], "dependency_not_authorized")
        self.assertEqual(result["data"]["failure"]["category"], "dependency")


if __name__ == "__main__": unittest.main()
