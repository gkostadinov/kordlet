"""Offline Git histories verify selected branches and cross-worker base import."""
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

from swarmhub.config import ConfigError
from swarmhub.controller import Controller
from swarmhub.source_sync import _remote_repo, policy, select_source
from swarmhub.worker import Worker, WorkerError


class SourcePolicyTests(unittest.TestCase):
    def project(self):
        return {"authorization": "Local branch fixture", "github_repo": "owner/repository",
                "source_sync": {"remote": "origin", "branches": ["main", "preview"], "default_branch": "main"}}

    def test_only_enrolled_branches_and_canonical_github_remotes_are_accepted(self):
        project = self.project()
        self.assertEqual(select_source(project, {"target_branch": "preview"})["branch"], "preview")
        self.assertEqual(select_source(project, {})["branch"], "main")
        for branch in ("secret", "--upload-pack=payload", "main:evil", "../main"):
            with self.subTest(branch=branch), self.assertRaises((ValueError, ConfigError)):
                select_source(project, {"target_branch": branch})
        for remote in ("https://github.com/owner/repository.git", "git@github.com:owner/repository.git",
                       "ssh://git@github.com/owner/repository.git"):
            self.assertEqual(_remote_repo(remote), "owner/repository")
        for remote in ("https://token@github.com/owner/repository.git", "https://github.com.evil/owner/repository",
                       "file:///private/repository", "ext::command", "https://github.com/owner/repository?token=secret",
                       "https://github.com:bad/owner/repository", "ssh://other@github.com/owner/repository.git"):
            self.assertIsNone(_remote_repo(remote))
        with self.assertRaises(ConfigError):
            policy({**project, "source_sync": {"remote": "https://github.com/other/repo", "branches": ["main"]}})

    def test_controller_preserves_source_when_merge_destination_changes(self):
        with tempfile.TemporaryDirectory() as directory:
            c = Controller({"data_dir": directory, "projects": {"demo": self.project()}})
            self.addCleanup(c.store.close)
            run = c.submit({"project": "demo", "idea": "Approved feature", "idempotency_key": "request"})
            saved = c.store.get("runs", run["id"])
            job = c.store.all("jobs", run["id"])[0]
            self.assertEqual(saved["source_context"], {"github_repo": "owner/repository", "branch": "main"})
            self.assertEqual(job["source_context"], saved["source_context"])
            self.assertEqual(c._workspace(job, saved)["source_context"], saved["source_context"])
            with c.store.transaction():
                saved["target_branch"] = "preview"
                next_job = c._job(saved, "implement", "Preserve the planning source")
            self.assertEqual(next_job["source_context"]["branch"], "main")
            self.assertEqual(c._workspace(next_job, saved)["source_context"]["branch"], "main")
            self.assertEqual(saved["target_branch"], "preview")
            with self.assertRaises(ConfigError):
                c._workspace({**next_job, "source_context": {"github_repo": "owner/repository", "branch": "preview"}}, saved)
            with self.assertRaises(ConfigError):
                c._workspace({**next_job, "source_context": {"github_repo": "owner/repository", "branch": "secret"}}, saved)

    def test_card_target_branch_becomes_the_frozen_planning_source(self):
        from swarmhub.board import get_board
        with tempfile.TemporaryDirectory() as directory:
            c = Controller({"data_dir": directory, "projects": {"demo": self.project()}})
            self.addCleanup(c.store.close)
            card = get_board(c).create_card({"project": "demo", "description": "Work on preview", "target_branch": "preview"})
            run = c.store.get("runs", card["run_id"])
            self.assertEqual(run["source_context"]["branch"], "preview")
            self.assertEqual(c.store.all("jobs", run["id"])[0]["source_context"]["branch"], "preview")


class SourceWorkspaceTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.writer = self.root / "writer"
        self.writer.mkdir()
        self.git(self.writer, "init", "-b", "main")
        self.git(self.writer, "config", "user.name", "Fixture")
        self.git(self.writer, "config", "user.email", "fixture@localhost")
        (self.writer / "value.txt").write_text("main")
        self.git(self.writer, "add", ".")
        self.git(self.writer, "commit", "-m", "Main source")
        self.main = self.git(self.writer, "rev-parse", "HEAD")
        self.remote = self.root / "remote.git"
        self.git(self.root, "clone", "--bare", str(self.writer), str(self.remote))
        self.stale = self.root / "stale-worker"
        self.git(self.root, "clone", str(self.remote), str(self.stale))
        self.git(self.writer, "remote", "add", "origin", str(self.remote))
        self.git(self.writer, "checkout", "-b", "preview")
        (self.writer / "value.txt").write_text("preview")
        self.git(self.writer, "commit", "-am", "Preview source")
        self.preview = self.git(self.writer, "rev-parse", "HEAD")
        self.git(self.writer, "push", "origin", "preview")
        self.git(self.writer, "checkout", "-b", "secret", self.main)
        (self.writer / "value.txt").write_text("unrelated")
        self.git(self.writer, "commit", "-am", "Unrelated source")
        self.unrelated = self.git(self.writer, "rev-parse", "HEAD")
        self.git(self.writer, "push", "origin", "secret")
        self.key = self.root / "worker.key"
        self.key.write_text("private-fixture-worker-key-1234567890")
        self.key.chmod(0o600)
        self.local = {"root": str(self.stale), "github_repo": "owner/repository", "source_sync": {
            "remote": "origin", "branches": ["main", "preview"], "default_branch": "main"}}
        self.worker = Worker({"id": "worker", "machine": "fixture", "controller": "http://127.0.0.1:1",
            "token_file": str(self.key), "state_dir": str(self.root / "state"),
            "harnesses": {"codex": {"binary": sys.executable}}, "projects": {"demo": self.local}})

    @staticmethod
    def git(root, *args):
        result = subprocess.run(["git", "-C", str(root), *args], capture_output=True, text=True)
        if result.returncode:
            raise AssertionError(result.stderr)
        return result.stdout.strip()

    def job(self, base=None):
        return {"id": "job-plan", "run_id": "run-source", "project": "demo", "stage": "plan", "attempt": 1,
                "workspace": {"base_commit": base, "bundles": [], "source_context": {
                    "github_repo": "owner/repository", "branch": "preview"}}}

    def github_identity_fixture(self):
        # Only remote identity discovery is stubbed. Fetch, object import,
        # ancestry checks and worktrees operate on real local Git repositories.
        real = self.worker._git
        def git(root, *args, **kwargs):
            if args[:3] == ("remote", "get-url", "--all"):
                return subprocess.CompletedProcess([], 0, "https://github.com/owner/repository.git", "")
            return real(root, *args, **kwargs)
        return patch.object(self.worker, "_git", side_effect=git)

    def test_planner_uses_selected_fetched_branch_preserving_primary_working_tree(self):
        (self.stale / "human-draft.txt").write_text("Preserve this uncommitted file")
        before = self.git(self.stale, "status", "--porcelain")
        with self.github_identity_fixture():
            cwd, base = self.worker._workspace(self.job(), self.local)
        self.assertEqual(base, self.preview)
        self.assertEqual((cwd / "value.txt").read_text(), "preview")
        self.assertEqual(self.git(self.stale, "rev-parse", "HEAD"), self.main)
        self.assertEqual(self.git(self.stale, "status", "--porcelain"), before)
        self.assertEqual(self.git(self.stale, "branch", "--show-current"), "main")

    def test_missing_pinned_commit_is_imported_without_changing_it_to_local_head(self):
        result = subprocess.run(["git", "-C", str(self.stale), "cat-file", "-e", self.preview], capture_output=True)
        self.assertNotEqual(result.returncode, 0)
        with self.github_identity_fixture():
            cwd, base = self.worker._workspace(self.job(self.preview), self.local)
        self.assertEqual(base, self.preview)
        self.assertEqual(self.git(cwd, "rev-parse", "HEAD"), self.preview)
        self.assertEqual(self.git(self.stale, "rev-parse", "HEAD"), self.main)

    def test_remote_advancement_does_not_replace_the_pinned_run_commit(self):
        self.git(self.writer, "checkout", "preview")
        (self.writer / "later.txt").write_text("Outside this run's pinned snapshot")
        self.git(self.writer, "add", ".")
        self.git(self.writer, "commit", "-m", "Later branch advancement")
        self.git(self.writer, "push", "origin", "preview")
        with self.github_identity_fixture():
            cwd, base = self.worker._workspace(self.job(self.preview), self.local)
        self.assertEqual(base, self.preview)
        self.assertFalse((cwd / "later.txt").exists())

    def test_shallow_worker_fetches_allowed_history_to_recover_pinned_ancestor(self):
        self.git(self.writer, "checkout", "preview")
        (self.writer / "later.txt").write_text("Later source")
        self.git(self.writer, "add", ".")
        self.git(self.writer, "commit", "-m", "Later branch advancement")
        self.git(self.writer, "push", "origin", "preview")
        shallow = self.root / "shallow-worker"
        self.git(self.root, "clone", "--depth", "1", "--branch", "preview", self.remote.as_uri(), str(shallow))
        self.assertEqual(self.git(shallow, "rev-parse", "--is-shallow-repository"), "true")
        local = {**self.local, "root": str(shallow)}
        with self.github_identity_fixture():
            cwd, base = self.worker._workspace(self.job(self.preview), local)
        self.assertEqual(base, self.preview)
        self.assertEqual(self.git(shallow, "rev-parse", "--is-shallow-repository"), "false")
        self.assertFalse((cwd / "later.txt").exists())

    def test_unrelated_commit_and_unenrolled_remote_fail_closed_before_worktree(self):
        with self.assertRaises(WorkerError):
            self.worker._workspace(self.job(), self.local)
        with self.github_identity_fixture(), self.assertRaisesRegex(WorkerError, "unavailable from the fetched allowed branch"):
            self.worker._workspace(self.job(self.unrelated), self.local)
        result = subprocess.run(["git", "-C", str(self.stale), "cat-file", "-e", self.unrelated], capture_output=True)
        self.assertNotEqual(result.returncode, 0, "Unrelated SHA must never be fetched")
        self.assertFalse((self.worker.state / "worktrees/demo/run-source/job-plan-attempt-1").exists())

    def test_existing_unrelated_commit_is_rejected_by_ancestry(self):
        self.git(self.stale, "fetch", str(self.remote), self.unrelated)
        with self.github_identity_fixture(), self.assertRaisesRegex(WorkerError, "outside the fetched allowed branch"):
            self.worker._workspace(self.job(self.unrelated), self.local)

    def test_controller_cannot_add_sync_to_an_unenrolled_local_project(self):
        local = {"root": str(self.stale)}
        with self.assertRaisesRegex(WorkerError, "no enrolled source sync policy"):
            self.worker._workspace(self.job(), local)
        job = self.job()
        job["workspace"].pop("source_context")
        with self.assertRaisesRegex(WorkerError, "did not supply"):
            self.worker._workspace(job, self.local)
        job = self.job()
        job["stage"] = "implement"
        with self.assertRaisesRegex(WorkerError, "pinned base"):
            self.worker._workspace(job, self.local)


if __name__ == "__main__":
    unittest.main()
