"""The worker removes its own finished job worktrees after a retention window.

Branches stay in the enrolled repository; checkouts with uncommitted work, or
that are not this worker's job branch, are kept for inspection.
"""
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time
import unittest
from unittest.mock import patch

from swarmhub.config import ConfigError
from swarmhub.worker import Worker

HOUR = 3600


def git(path, *args):
    result = subprocess.run(["git", "-c", "user.name=T", "-c", "user.email=t@localhost", "-c", "commit.gpgsign=false",
                             "-C", str(path), *args], capture_output=True, text=True)
    if result.returncode:
        raise AssertionError(result.stderr)
    return result.stdout.strip()


class JobWorktreeRetentionTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name).resolve()
        self.repo = self.root / "source"
        self.repo.mkdir()
        git(self.repo, "init", "-q", "-b", "main")
        (self.repo / "app.txt").write_text("base\n")
        git(self.repo, "add", ".")
        git(self.repo, "commit", "-qm", "base")
        self.base = git(self.repo, "rev-parse", "HEAD")
        key = self.root / "worker.key"
        key.write_text("a-private-worker-secret-123456789\n")
        key.chmod(0o600)
        self.settings = {"id": "w", "machine": "mac", "controller": "http://127.0.0.1:1", "token_file": str(key),
                         "state_dir": str(self.root / "state"), "harnesses": {"codex": {"binary": sys.executable}},
                         "projects": {"demo": {"root": str(self.repo)}}}
        self.worker = Worker(self.settings)

    def run_plan(self, job_id="job-plan"):
        job = {"id": job_id, "run_id": "run-1", "project": "demo", "stage": "plan", "harness": "codex", "title": "Plan",
               "prompt": "Plan it", "lease_token": "lease-token-1234567890-abcdef",
               "workspace": {"base_commit": self.base, "bundles": []}, "project_config": {}}
        with patch("swarmhub.worker.run_harness", return_value={"ok": True, "summary": "Plan", "data": {}}):
            result = self.worker.execute(job)
        self.assertTrue(result["ok"], result)
        return self.worker.worktrees / "demo" / "run-1" / (job_id + "-attempt-1")

    def registry(self):
        path = self.worker.state / "job-worktrees.json"
        return json.loads(path.read_text()) if path.exists() else {}

    def legacy_worktree(self, branch, name, age_hours):
        path = self.worker.worktrees / "demo" / "run-old" / name
        git(self.repo, "worktree", "add", "-q", "-b", branch, str(path), self.base)
        stamp = time.time() - age_hours * HOUR
        os.utime(path / ".git", (stamp, stamp))
        return path

    def test_finished_worktree_is_removed_after_retention_and_its_branch_kept(self):
        path = self.run_plan()
        self.assertIsInstance(self.registry()[str(path)]["finished_at"], float)
        self.worker._gc_job_worktrees()
        self.assertTrue(path.exists())
        self.worker._gc_job_worktrees(now=time.time() + 73 * HOUR)
        self.assertFalse(path.exists())
        self.assertFalse((self.worker.worktrees / "demo").exists())  # empty run and project folders go too
        self.assertNotIn(str(path), git(self.repo, "worktree", "list", "--porcelain"))
        self.assertEqual(git(self.repo, "branch", "--list", "codex/swarm-w-*"), "codex/swarm-w-job-plan-attempt-1")
        self.assertEqual(self.registry(), {})

    def test_uncommitted_work_is_kept_for_inspection(self):
        path = self.run_plan()
        (path / "app.txt").write_text("unsaved agent change\n")
        (path / "notes.txt").write_text("new file\n")
        self.worker._gc_job_worktrees(now=time.time() + 73 * HOUR)
        self.assertEqual((path / "app.txt").read_text(), "unsaved agent change\n")
        self.assertTrue(self.registry()[str(path)]["retained"])
        with patch.object(self.worker, "_git", side_effect=AssertionError("retained checkouts are not inspected again")):
            self.worker._gc_job_worktrees(now=time.time() + 200 * HOUR)
        self.assertTrue(path.exists())

    def test_installed_dependencies_do_not_keep_a_checkout(self):
        path = self.run_plan()
        for folder in ("node_modules/pkg", ".kordlet-dependencies/python", "apps/web/node_modules/pkg"):
            (path / folder).mkdir(parents=True)
            (path / folder / "file.js").write_text("installed\n")
        self.worker._gc_job_worktrees(now=time.time() + 73 * HOUR)
        self.assertFalse(path.exists())

    def test_checkouts_from_before_the_registry_count_from_creation(self):
        old = self.legacy_worktree("codex/swarm-w-job-old-attempt-1", "job-old-attempt-1", 97)
        recent = self.legacy_worktree("codex/swarm-w-job-new-attempt-1", "job-new-attempt-1", 90)
        other = self.legacy_worktree("codex/swarm-other-job-x-attempt-1", "job-x-attempt-1", 200)
        self.worker._gc_job_worktrees()
        self.assertFalse(old.exists())
        self.assertTrue(recent.exists())  # unfinished entries wait retention plus a day
        self.assertTrue(other.exists())  # another worker's branch is never removed
        self.assertTrue(self.registry()[str(other)]["retained"])
        self.assertIn("codex/swarm-w-job-old-attempt-1", git(self.repo, "branch", "--list"))

    def test_zero_retention_removes_the_worktree_when_the_job_ends(self):
        self.worker = Worker({**self.settings, "job_worktree_retention_hours": 0})
        path = self.run_plan()
        self.assertFalse(path.exists())
        self.assertEqual(self.registry(), {})

    def test_retention_must_be_a_bounded_number_of_hours(self):
        for value in (-1, 9000, True, "72"):
            with self.assertRaises(ConfigError):
                Worker({**self.settings, "job_worktree_retention_hours": value})
        for value in (-1, True, "40"):
            with self.assertRaises(ConfigError):
                Worker({**self.settings, "min_free_disk_gb": value})

    def test_command_stage_checkouts_are_removed_when_the_job_ends(self):
        # On 2026-10-28 merge polls every two minutes kept one 836 MB checkout each until the disk filled.
        path = self.run_plan()
        self.assertEqual(self.registry()[str(path)]["stage"], "plan")
        self.assertTrue(path.exists())  # agent work keeps its retention window
        entries = self.registry(); entries[str(path)].update(stage="merge", finished_at=None)
        (self.worker.state / "job-worktrees.json").write_text(json.dumps(entries))
        self.worker._finish_worktrees("job-plan")
        self.assertFalse(path.exists())
        self.assertEqual(self.registry(), {})

    def test_disk_pressure_removes_the_oldest_finished_checkouts_first(self):
        old, dirty, new = self.run_plan("job-old"), self.run_plan("job-dirty"), self.run_plan("job-new")
        (dirty / "app.txt").write_text("unsaved agent change\n")
        entries = self.registry()
        for path, age in ((old, 30), (dirty, 20), (new, 10)):
            entries[str(path)]["finished_at"] = time.time() - age * HOUR
        (self.worker.state / "job-worktrees.json").write_text(json.dumps(entries))
        record = self.worker.state / "dependency-cache" / (__import__("hashlib").sha256(str(old.resolve()).encode()).hexdigest() + ".json")
        record.parent.mkdir(exist_ok=True); record.write_text("{}")
        low, enough = self.worker._min_free_bytes - 1, self.worker._min_free_bytes
        # Space returns once two checkouts are gone; the dirty one is skipped, never removed.
        free = lambda: low if sum(path.exists() for path in (old, new)) == 2 else enough
        with patch.object(self.worker, "_free_bytes", side_effect=free):
            self.assertTrue(self.worker._relieve_disk_pressure())
        self.assertFalse(old.exists())
        self.assertFalse(record.exists())  # the dependency installer's record goes with its checkout
        self.assertTrue(dirty.exists())
        self.assertTrue(new.exists())  # free space was back above the floor

    def test_a_finished_agent_checkout_keeps_its_source_but_drops_ignored_build_output(self):
        (self.repo / ".gitignore").write_text("target/\n")
        git(self.repo, "add", "."); git(self.repo, "commit", "-qm", "ignore build output")
        self.base = git(self.repo, "rev-parse", "HEAD")
        def harness(*args, **kwargs):
            cwd = Path(args[3])
            (cwd / "target/debug").mkdir(parents=True); (cwd / "target/debug/engine").write_bytes(b"x" * 1024)
            (cwd / "notes.txt").write_text("agent source change\n")
            return {"ok": True, "summary": "Plan", "data": {}}
        job = {"id": "job-build", "run_id": "run-1", "project": "demo", "stage": "plan", "harness": "codex", "title": "Plan",
               "prompt": "Plan it", "lease_token": "lease-token-1234567890-abcdef", "workspace": {"base_commit": self.base, "bundles": []}, "project_config": {}}
        with patch("swarmhub.worker.run_harness", side_effect=harness):
            self.worker.execute(job)
        path = self.worker.worktrees / "demo" / "run-1" / "job-build-attempt-1"
        self.assertFalse((path / "target").exists())
        self.assertEqual((path / "notes.txt").read_text(), "agent source change\n")  # kept for inspection

    def test_no_work_is_claimed_while_another_checkout_would_not_fit(self):
        with patch.object(self.worker, "_free_bytes", return_value=1024 ** 3):
            self.assertFalse(self.worker._relieve_disk_pressure())
        with patch.object(self.worker, "_free_bytes", return_value=100 * 1024 ** 3):
            self.assertTrue(self.worker._relieve_disk_pressure())


if __name__ == "__main__":
    unittest.main()
