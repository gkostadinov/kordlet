"""Real Git prerequisite checkpoints survive the cross-card planning boundary."""
import base64
from pathlib import Path
import subprocess
import sys
import unittest
from unittest.mock import patch

import test_brainstorm as fixtures
from swarmhub.worker import Worker, WorkerError


class BrainstormDependencyTests(unittest.TestCase):
    def setUp(self):
        self.f = fixtures.BrainstormTests(); self.f.setUp(); self.addCleanup(self.f.doCleanups)
        self.c = self.f.c; self.board = self.f.board
        self.root = Path(self.f.temp.name).resolve(); self.repo = self.root / "repo"; self.repo.mkdir()
        for argv in (("init", "-b", "main"), ("config", "user.name", "Fixture"), ("config", "user.email", "fixture@example.invalid")):
            self.git(self.repo, *argv)
        (self.repo / "base.txt").write_text("original")
        self.git(self.repo, "add", "."); self.git(self.repo, "commit", "-m", "Base")
        self.base = self.git(self.repo, "rev-parse", "HEAD")
        self.git(self.repo, "checkout", "-b", "feature")
        (self.repo / "first-feature.txt").write_text("verified prerequisite")
        self.git(self.repo, "add", "."); self.git(self.repo, "commit", "-m", "First feature")
        self.head = self.git(self.repo, "rev-parse", "HEAD")
        bundle = self.root / "source.bundle"
        self.git(self.repo, "bundle", "create", str(bundle), self.base + "..HEAD")
        self.bundle = bundle.read_bytes(); self.git(self.repo, "checkout", "main")
        draft = self.f.ready()
        cards = self.f.m.commit(draft["id"], {"revision": draft["revision"], "idempotency_key": "commit"}, self.f.owner)["created_cards"]
        self.first, self.second = cards
        self.finish_prerequisite()
        key = self.root / "worker.key"; key.write_text("private-fixture-token-1234567890"); key.chmod(0o600)
        self.local = {"root": str(self.repo)}
        self.worker = Worker({"id": "worker", "machine": "fixture", "controller": "http://127.0.0.1:1", "token_file": str(key),
            "state_dir": str(self.root / "worker-state"), "projects": {"demo": self.local}, "harnesses": {"codex": {"binary": sys.executable}}})

    @staticmethod
    def git(path, *argv):
        return subprocess.run(["git", "-C", str(path), *argv], check=True, capture_output=True, text=True).stdout.strip()

    def finish(self, job, data, summary="Passed"):
        self.c.complete("worker", {"job_id": job["id"], "lease_token": job["lease_token"], "result": {"ok": True, "summary": summary, "data": data}})

    def checkpoint(self, job):
        artifact = self.c.upload_artifact("worker", {"job_id": job["id"], "lease_token": job["lease_token"], "name": "source.bundle",
            "data": base64.b64encode(self.bundle).decode()})
        return {"base_commit": self.base, "head": self.head, "bundle": {"id": artifact["id"], "sha256": artifact["sha256"],
            "base_commit": self.base, "head": self.head}}

    def finish_prerequisite(self):
        self.board.move_card(self.first["id"], {"lane": "plan"}); job = self.c.claim("worker")["job"]
        self.finish(job, {"git": {"base_commit": self.base, "head": self.base}, "summary": "Implementation plan", "tasks": [
            {"id": "feature", "title": "First feature", "prompt": "Implement", "harness": "codex"}]})
        self.board.move_card(self.first["id"], {"lane": "implement"}); job = self.c.claim("worker")["job"]
        self.finish(job, {"git": self.checkpoint(job)})
        self.board.move_card(self.first["id"], {"lane": "test"}); job = self.c.claim("worker")["job"]
        self.finish(job, {"git": self.checkpoint(job), "commands": [{"argv": ["@python", "check.py"], "returncode": 0}]})
        self.board.move_card(self.first["id"], {"lane": "review"}); job = self.c.claim("worker")["job"]
        self.finish(job, {"git": {"base_commit": self.base, "head": self.head}, "approved": True, "summary": "Approved"})
        self.board.move_card(self.first["id"], {"lane": "done"})

    def test_verified_bundle_is_copied_to_child_and_used_by_plan_and_every_implementation(self):
        card = self.board.move_card(self.second["id"], {"lane": "plan"})
        plan = self.c.claim("worker")["job"]
        seed = plan["workspace"]["bundles"][0]
        self.assertEqual(self.c._artifact_meta(seed["id"])["run_id"], card["run_id"])
        self.assertEqual(plan["workspace"]["expected_commit"], self.head)
        with patch.object(self.worker, "_request", side_effect=lambda path: self.c.download_artifact(path.rsplit("/", 1)[-1])):
            cwd, base = self.worker._workspace(plan, self.local)
        self.assertEqual((cwd / "first-feature.txt").read_text(), "verified prerequisite")
        self.finish(plan, {"git": {"base_commit": base, "head": self.head}, "summary": "Preserve prerequisite", "tasks": [
            {"id": "a", "title": "Second A", "prompt": "Extend A", "harness": "codex"},
            {"id": "b", "title": "Second B", "prompt": "Extend B", "harness": "claude"}]})
        self.board.move_card(self.second["id"], {"lane": "implement"})
        run = self.c.store.get("runs", card["run_id"])
        implementations = [job for job in self.c.store.all("jobs", run["id"]) if job["stage"] == "implement"]
        self.assertEqual(len(implementations), 2)
        for job in implementations:
            workspace = self.c._workspace(job, run)
            self.assertIn(seed, workspace["bundles"])
            with patch.object(self.worker, "_request", side_effect=lambda path: self.c.download_artifact(path.rsplit("/", 1)[-1])):
                cwd, _ = self.worker._workspace({**job, "attempt": 1, "workspace": workspace}, self.local)
            self.assertTrue((cwd / "first-feature.txt").exists())
        self.assertEqual(self.git(self.repo, "rev-parse", "HEAD"), self.base)

    def test_missing_or_tampered_prerequisite_proof_never_creates_dependent_run(self):
        parent = self.c.store.get("runs", self.board.card(self.first["id"])["run_id"])
        test = self.c.store.get("jobs", parent["tested_job_id"])
        bundle = test["result"]["data"]["git"]["bundle"]
        (self.c.artifacts_dir / (bundle["id"] + ".bundle")).write_bytes(b"tampered")
        count = len(self.c.store.all("runs"))
        with self.assertRaisesRegex(ValueError, "checksum"):
            self.board.move_card(self.second["id"], {"lane": "plan"})
        self.assertEqual(len(self.c.store.all("runs")), count)
        self.assertIsNone(self.board.card(self.second["id"])["run_id"])

    def test_publishing_dependency_uses_fresh_target_and_requires_actual_merged_ancestor(self):
        self.git(self.repo, "checkout", "-b", "release", self.head)
        (self.repo / "newer.txt").write_text("new destination work")
        self.git(self.repo, "add", "."); self.git(self.repo, "commit", "-m", "Destination advanced")
        current = self.git(self.repo, "rev-parse", "HEAD")
        remote = self.root / "remote.git"; self.git(self.root, "clone", "--bare", str(self.repo), str(remote))
        self.git(self.repo, "remote", "add", "origin", str(remote)); self.git(self.repo, "checkout", "main")
        policy = {"github_repo": "owner/repo", "source_sync": {"remote": "origin", "branches": ["release"], "default_branch": "release"}}
        self.c.config["projects"]["demo"].update(**policy, completion_action="merge", merge_enabled=True, merge_policy="pull_request")
        first = self.board._raw(self.first["id"]); parent = self.c.store.get("runs", first["run_id"])
        first.update(target_branch="release", completion_action="merge"); first["completion"]["action"] = "merge"; self.board._put(first)
        parent.update(source_context={"github_repo": "owner/repo", "branch": "release"}, merge_job_id="job-merged")
        parent["completion"].update(action="merge", merge_job_id="job-merged"); self.c.store.put("runs", parent)
        self.c.store.put("jobs", {"id": "job-merged", "run_id": parent["id"], "status": "succeeded", "stage": "merge", "project": "demo", "cycle": 0,
            "result": {"ok": True, "data": {"merge": {"merged": True, "head": self.head, "target_branch": "release", "merge_commit": self.head, "verified_via": "github_api"}}}})
        second = self.board._raw(self.second["id"]); second.update(target_branch="release", completion_action="merge"); self.board._put(second)
        card = self.board.move_card(second["id"], {"lane": "plan"}); plan = self.c.claim("worker")["job"]
        self.assertEqual(plan["workspace"]["required_ancestor_commits"], [self.head])
        self.assertEqual(plan["workspace"]["bundles"], [])
        self.local.update(policy)
        real = self.worker._git
        def git(path, *args, **kwargs):
            if args[:3] == ("remote", "get-url", "--all"):
                return subprocess.CompletedProcess([], 0, "https://github.com/owner/repo.git", "")
            return real(path, *args, **kwargs)
        with patch.object(self.worker, "_git", side_effect=git):
            cwd, base = self.worker._workspace(plan, self.local)
        self.assertEqual(base, current)
        self.assertTrue((cwd / "first-feature.txt").exists()); self.assertTrue((cwd / "newer.txt").exists())
        wrong = {**plan, "id": "job-missing-ancestor", "workspace": {**plan["workspace"], "required_ancestor_commits": ["f" * 40]}}
        with patch.object(self.worker, "_git", side_effect=git), self.assertRaises(WorkerError):
            self.worker._workspace(wrong, self.local)


if __name__ == "__main__": unittest.main()
