"""Declared dependencies install only inside isolated worktrees, never via model argv."""
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

from swarmhub.dependencies import DependencyError, prepare, resolve_command


class DependencyTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(); self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name).resolve(); self.cwd = self.root / "worktree"; self.cwd.mkdir()
        (self.cwd / ".git").write_text("gitdir: /private/test/git/worktrees/fixture\n")
        self.package = self.cwd / "apps/desktop"; self.package.mkdir(parents=True)
        (self.package / "package.json").write_text(json.dumps({"name": "fixture", "devDependencies": {"svelte-kit-fixture": "1.0.0"}}))
        (self.package / "package-lock.json").write_text(json.dumps({"lockfileVersion": 3, "packages": {}}))
        self.state = self.root / "state"
        self.commands = [["npm", "--prefix", "apps/desktop", "run", "check"]]
        self.calls = []

    def runner(self, argv, cwd, **options):
        self.calls.append((argv, cwd, options))
        (Path(cwd) / "node_modules").mkdir(exist_ok=True)
        return {"returncode": 0, "error": None, "duration_s": .01}

    def install(self, **options):
        with patch("swarmhub.dependencies.resolve_command", side_effect=lambda command: command):
            return prepare(self.cwd, self.commands, self.state, runner=self.runner, **options)

    def test_installs_declared_prefix_with_dev_dependencies_no_lifecycle_or_global_mutation(self):
        events = []; result = self.install(emit=lambda kind, data: events.append((kind, data)))
        command, cwd, options = self.calls[0]
        self.assertEqual(cwd, self.package)
        self.assertEqual(command[:2], ["npm", "ci"])
        for flag in ("--ignore-scripts", "--include=dev", "--global=false", "--no-audit", "--no-fund", "--prefer-offline"):
            self.assertIn(flag, command)
        self.assertEqual(command[command.index("--prefix") + 1], str(self.package))
        self.assertEqual(command[command.index("--cache") + 1], str(self.state / "npm-cache"))
        self.assertEqual(result["packages"][0]["status"], "installed")
        self.assertTrue(events)
        self.assertLessEqual(options["timeout_s"], 600)

    def test_cache_requires_same_manifest_digest_and_runtime_directory(self):
        self.install(); self.install()
        self.assertEqual(len(self.calls), 1)
        (self.package / "package.json").write_text(json.dumps({"devDependencies": {"svelte-kit-fixture": "1.0.0"}, "scripts": {"check": "changed"}}))
        self.install(); self.assertEqual(len(self.calls), 2)
        shutil.rmtree(self.package / "node_modules")
        self.install(); self.assertEqual(len(self.calls), 3)

    def test_lock_changes_or_missing_lock_fail_without_source_acceptance(self):
        def changes(argv, cwd, **options):
            result = self.runner(argv, cwd, **options)
            (self.package / "package-lock.json").write_text("changed")
            return result
        with patch("swarmhub.dependencies.resolve_command", side_effect=lambda command: command), self.assertRaises(DependencyError) as error:
            prepare(self.cwd, self.commands, self.state, runner=changes)
        self.assertEqual(error.exception.reason, "dependency_lock_changed")
        (self.package / "package-lock.json").unlink()
        with self.assertRaises(DependencyError) as error: self.install()
        self.assertEqual(error.exception.reason, "dependency_lock_missing")

    def test_primary_checkout_outside_prefix_and_local_dependency_escape_are_rejected(self):
        (self.cwd / ".git").unlink(); (self.cwd / ".git").mkdir()
        with self.assertRaises(DependencyError): self.install()
        (self.cwd / ".git").rmdir(); (self.cwd / ".git").write_text("gitdir: /private/test\n")
        with self.assertRaises(DependencyError):
            prepare(self.cwd, [["npm", "--prefix", "../outside", "test"]], self.state, runner=self.runner)
        (self.package / "package.json").write_text(json.dumps({"dependencies": {"bad": "file:../../../../outside"}}))
        with self.assertRaises(DependencyError): self.install()
        self.assertEqual(self.calls, [])

    def test_external_runtime_symlink_is_never_reused_or_overwritten(self):
        outside = self.root / "unrelated-runtime"; outside.mkdir()
        (outside / "keep").write_text("untouched")
        (self.package / "node_modules").symlink_to(outside, target_is_directory=True)
        with self.assertRaises(DependencyError) as error: self.install()
        self.assertEqual(error.exception.reason, "dependency_scope")
        self.assertEqual((outside / "keep").read_text(), "untouched")
        self.assertEqual(self.calls, [])

    def test_cancelled_or_failed_installs_have_bounded_redacted_diagnostics(self):
        with self.assertRaises(DependencyError) as error: self.install(cancelled=lambda: True)
        self.assertEqual(error.exception.reason, "dependency_cancelled")
        def failure(argv, cwd, **options):
            options["on_line"]("stderr", "Bearer private-fixture-secret-value")
            return {"returncode": 1, "error": None, "duration_s": .01}
        with patch("swarmhub.dependencies.resolve_command", side_effect=lambda command: command), self.assertRaises(DependencyError) as error:
            prepare(self.cwd, self.commands, self.state, runner=failure)
        self.assertNotIn("private-fixture-secret-value", str(error.exception))

    def test_pinned_corepack_manager_is_selected_and_unpinned_manager_rejected(self):
        for manager, lock in (("pnpm@9.15.4", "pnpm-lock.yaml"), ("yarn@4.6.0", "yarn.lock")):
            (self.package / "package.json").write_text(json.dumps({"packageManager": manager, "dependencies": {"fixture": "1.0.0"}}))
            (self.package / lock).write_text("declared lock")
            def runner(argv, cwd, **options):
                self.calls.append((argv, cwd, options))
                (self.package / "node_modules").mkdir(exist_ok=True)
                (self.package / ".yarn").mkdir(exist_ok=True); (self.package / ".yarn/install-state.gz").write_bytes(b"state")
                return {"returncode": 0, "error": None, "duration_s": .01}
            with patch("swarmhub.dependencies.resolve_command", side_effect=lambda command: command):
                prepare(self.cwd, self.commands, self.state, runner=runner)
            self.assertEqual(self.calls[-1][0][:3], ["corepack", manager.split("@")[0], "install"])
        (self.package / "package.json").write_text(json.dumps({"packageManager": "pnpm@latest", "dependencies": {"x": "1"}}))
        with self.assertRaises(DependencyError): self.install()

    def test_windows_npm_uses_installed_node_cli_without_cmd_shell(self):
        node = self.root / "node.exe"; node.write_bytes(b"node")
        cli = self.root / "node_modules/npm/bin/npm-cli.js"; cli.parent.mkdir(parents=True); cli.write_text("installed npm")
        def which(tool): return str(node) if tool in {"node", "node.exe"} else str(self.root / "npm.cmd")
        with patch("swarmhub.dependencies.shutil.which", side_effect=which):
            command = resolve_command(["npm", "--prefix", "a path", "test"], platform="nt")
        self.assertEqual(command, [str(node), str(cli), "--prefix", "a path", "test"])
        self.assertFalse(any(arg in {"cmd.exe", "/c", "powershell"} for arg in command))

    def test_python_pinned_requirements_use_worktree_venv_and_reject_options(self):
        (self.cwd / "requirements.txt").write_text("fixture==1.2.3\n")
        calls = []
        python = self.cwd / ".kordlet-dependencies/python" / ("Scripts/python.exe" if os.name == "nt" else "bin/python")
        def runner(argv, cwd, **options):
            calls.append((argv, options))
            python.parent.mkdir(parents=True, exist_ok=True); python.write_text("venv runtime")
            return {"returncode": 0, "error": None, "duration_s": .01}
        result = prepare(self.cwd, [["@python", "-m", "pytest"]], self.state, runner=runner)
        self.assertEqual(result["python"], str(python))
        self.assertEqual(calls[0][0][1:3], ["-m", "venv"])
        self.assertEqual(calls[1][0][0], str(python))
        self.assertEqual(calls[1][1]["env"]["PIP_CONFIG_FILE"], os.devnull)
        (self.cwd / "requirements.txt").write_text("--target /outside\n")
        with self.assertRaises(DependencyError): prepare(self.cwd, [["@python", "-m", "pytest"]], self.state, runner=runner)


if __name__ == "__main__": unittest.main()
