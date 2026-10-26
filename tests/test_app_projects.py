"""Jobs land in the owner's existing Codex app / Claude Desktop project for the repository.

Codex: the app-server thread is started with the projectId of the existing
project whose root is the owner's checkout. Claude: the job runs in a detached,
locked linked worktree of that checkout under <checkout>/.claude/worktrees, the
only place Claude Desktop maps an imported session to its base repository.
"""
import base64
import hashlib
import json
import os
from pathlib import Path
import sqlite3
import subprocess
import sys
import tempfile
import time
import unittest
from unittest.mock import patch

from swarmhub.adapters import run_harness
from swarmhub.worker import Worker, app_project_candidates, repo_identity
from tests.test_native_sessions import FAKE_CODEX, THREAD


def git(path, *args):
    result = subprocess.run(["git", "-c", "user.name=T", "-c", "user.email=t@localhost", "-c", "commit.gpgsign=false",
                             "-C", str(path), *args], capture_output=True, text=True)
    if result.returncode:
        raise AssertionError(result.stderr)
    return result.stdout.strip()


class IdentityTests(unittest.TestCase):
    def test_remote_urls_normalize_to_host_owner_repo(self):
        for url in ("git@github.com:Acme/Widget.git", "https://github.com/acme/widget", "https://user:token@github.com/acme/widget.git",
                    "ssh://git@github.com/acme/widget.git", "github.com:acme/widget"):
            self.assertEqual(repo_identity(url), "github.com/acme/widget", url)
        for url in ("/srv/repos/widget.git", "C:/repos/widget", "file:///tmp/widget", "https://github.com/acme", "", None, "https://github.com/a/../b"):
            self.assertIsNone(repo_identity(url), url)


class AppProjectTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name).resolve()
        self.owner = self.root / "Development" / "Widget"
        self.owner.mkdir(parents=True)
        git(self.owner, "init", "-q", "-b", "main")
        git(self.owner, "remote", "add", "origin", "git@github.com:Acme/Widget.git")
        (self.owner / ".gitignore").write_text(".claude/\n")
        (self.owner / "app.txt").write_text("owner\n")
        git(self.owner, "add", ".")
        git(self.owner, "commit", "-qm", "owner base")
        # Owner hooks must never run for Kordlet's git operations.
        hooks = self.owner / ".git" / "hooks"
        for name in ("post-checkout", "pre-commit", "post-commit"):
            (hooks / name).write_text("#!/bin/sh\ntouch \"" + str(self.root / ("hook-ran-" + name)) + "\"\n")
            (hooks / name).chmod(0o755)
        self.managed = self.root / "state" / "managed-sources" / "repo-acme-widget"
        subprocess.run(["git", "clone", "-q", str(self.owner), str(self.managed)], check=True, capture_output=True)
        git(self.managed, "remote", "set-url", "origin", "https://github.com/acme/widget.git")
        (self.managed / "managed.txt").write_text("only in the worker's source\n")
        git(self.managed, "add", ".")
        git(self.managed, "commit", "-qm", "managed only")
        self.base = git(self.managed, "rev-parse", "HEAD")
        self.home = self.root / "home"
        codex = self.home / ".codex"
        codex.mkdir(parents=True)
        database = sqlite3.connect(codex / "state_5.sqlite")
        database.execute("create table project_roots (project_id text, position integer, path text)")
        database.executemany("insert into project_roots values (?, 0, ?)", [("p-other", str(self.root / "missing")), ("p-widget", str(self.owner))])
        database.commit()
        database.close()
        key = self.root / "worker.key"
        key.write_text("a-private-worker-secret-123456789\n")
        key.chmod(0o600)
        self.state = self.root / "worker-state"
        self.worker = Worker({"id": "w", "machine": "mac", "controller": "http://127.0.0.1:1", "token_file": str(key),
                              "state_dir": str(self.state), "app_projects": True, "app_projects_home": str(self.home),
                              "harnesses": {"claude": {"binary": sys.executable}, "codex": {"binary": sys.executable}},
                              "projects": {"widget": {"root": str(self.managed), "managed": True, "github_repo": "acme/widget"}}})
        self.local = self.worker.projects["widget"]

    def owner_snapshot(self):
        return (git(self.owner, "for-each-ref"), git(self.owner, "status", "--porcelain"), git(self.owner, "rev-parse", "HEAD"))

    def job(self, stage="implement", harness="claude", **updates):
        return {"id": "job-" + stage + "-" + harness, "run_id": "run-1", "project": "widget", "stage": stage, "harness": harness,
                "title": "Widget fix", "prompt": "Do it", "lease_token": "lease-token-1234567890-abcdef",
                "workspace": {"base_commit": self.base, "bundles": []}, "project_config": {}, **updates}

    def test_candidates_come_from_codex_and_claude_desktop_state(self):
        state = self.home / ".codex" / ".codex-global-state.json"
        state.write_text(json.dumps({"local-projects": {"local-1": {"rootPaths": [str(self.owner)]}},
                                     "electron-saved-workspace-roots": ["/somewhere/else", "relative/ignored"]}))
        desktop = self.root / "Claude"
        session = desktop / "claude-code-sessions" / "acct" / "org" / "local_1.json"
        session.parent.mkdir(parents=True)
        session.write_text(json.dumps({"cwd": str(self.owner / ".claude" / "worktrees" / "x"), "originCwd": str(self.owner)}))
        found = app_project_candidates(self.home, appdata=desktop)
        self.assertEqual(found[str(self.owner)], 3)  # Codex project root, Codex saved project, Claude Desktop session
        self.assertIn("/somewhere/else", found)
        self.assertNotIn("relative/ignored", found)

    def test_discovery_matches_origin_and_respects_overrides(self):
        self.assertEqual(self.worker._owner_checkout(self.local), self.owner)
        self.assertIsNone(self.worker._owner_checkout(dict(self.local, app_project_root=False)))
        self.assertIsNone(self.worker._owner_checkout(dict(self.local, managed=False)))  # enrolled roots are the owner's choice
        self.assertIsNone(self.worker._owner_checkout(dict(self.local, github_repo="acme/other")))
        self.assertEqual(self.worker._owner_checkout(dict(self.local, managed=False, app_project_root=str(self.owner))), self.owner)
        self.assertIsNone(self.worker._owner_checkout(dict(self.local, github_repo="acme/other", app_project_root=str(self.owner))))
        linked = self.root / "linked"
        git(self.owner, "worktree", "add", "-q", "--detach", str(linked))
        self.assertIsNone(self.worker._owner_checkout(dict(self.local, app_project_root=str(linked))))  # main checkouts only
        git(self.owner, "worktree", "remove", "--force", str(linked))
        self.worker.config["app_projects"] = False
        self.assertIsNone(self.worker._owner_checkout(self.local))

    def test_claude_agent_job_runs_in_a_locked_detached_worktree_of_the_owner_checkout(self):
        before = self.owner_snapshot()
        seen = {}
        def harness(*args, **kwargs):
            cwd = seen["cwd"] = args[3]
            seen["settings"] = args[1]
            self.assertEqual(Path(subprocess.run(["git", "-C", str(cwd), "rev-parse", "--path-format=absolute", "--git-common-dir"],
                                                 capture_output=True, text=True).stdout.strip()), self.owner / ".git")
            (cwd / "feature.txt").write_text("job change\n")
            return {"ok": True, "summary": "Implemented", "data": {}}
        def request(path, body=None):
            raw = base64.b64decode(body["data"])
            return {"id": "artifact-bundle", "sha256": hashlib.sha256(raw).hexdigest(), "run_id": "run-1", "job_id": body["job_id"]}
        with patch("swarmhub.worker.run_harness", side_effect=harness), patch.object(self.worker, "_request", side_effect=request):
            result = self.worker.execute(self.job())
        self.assertTrue(result["ok"], result)
        cwd = seen["cwd"]
        self.assertEqual(cwd, self.owner / ".claude" / "worktrees" / "kordlet-job-implement-claude-attempt-1")
        self.assertEqual(seen["settings"]["_app_project_root"], str(self.owner))
        self.assertEqual(result["data"]["app_project"], {"root": str(self.owner), "owner_worktree": True})
        self.assertEqual(self.owner_snapshot(), before)  # no refs, no status change, HEAD untouched
        listing = git(self.owner, "worktree", "list", "--porcelain")
        self.assertIn("worktree " + str(cwd) + "\nHEAD ", listing)
        self.assertIn("detached", listing.split("worktree " + str(cwd))[1].split("\n\n")[0])
        self.assertIn("locked Kordlet job job-implement-claude", listing)
        self.assertEqual(git(cwd, "log", "-1", "--format=%s"), "Swarm Hub: job-implement-claude")
        self.assertEqual(git(cwd, "rev-parse", "HEAD~1"), self.base)  # the managed base was fetched as objects only
        self.assertFalse((self.owner / ".git" / "FETCH_HEAD").exists())
        self.assertEqual(sorted(path.name for path in self.root.glob("hook-ran-*")), [])
        registry = json.loads((self.state / "app-worktrees.json").read_text())
        self.assertIsInstance(registry[str(cwd)]["finished_at"], float)
        # Retention keeps it for the apps; afterwards GC removes it and its admin data.
        self.worker._gc_owner_worktrees()
        self.assertTrue(cwd.exists())
        self.worker._gc_owner_worktrees(now=time.time() + 73 * 3600)
        self.assertFalse(cwd.exists())
        self.assertNotIn(str(cwd), git(self.owner, "worktree", "list", "--porcelain"))
        self.assertEqual(list((self.owner / ".git" / "worktrees").iterdir()) if (self.owner / ".git" / "worktrees").exists() else [], [])
        self.assertEqual(json.loads((self.state / "app-worktrees.json").read_text()), {})
        self.assertEqual(self.owner_snapshot(), before)

    def test_zero_retention_removes_the_owner_worktree_when_the_job_ends(self):
        self.worker._owner_retention_s = 0
        with patch("swarmhub.worker.run_harness", return_value={"ok": True, "summary": '{"approved":true,"summary":"ok"}', "data": {}}):
            result = self.worker.execute(self.job("review"))
        self.assertTrue(result["ok"], result)
        self.assertFalse((self.owner / ".claude" / "worktrees" / "kordlet-job-review-claude-attempt-1").exists())
        self.assertNotIn("kordlet-", git(self.owner, "worktree", "list", "--porcelain"))

    def test_other_jobs_keep_the_workers_own_worktrees(self):
        seen = []
        def harness(*args, **kwargs):
            seen.append((args[4], args[3], args[1].get("_app_project_root")))
            return {"ok": True, "summary": "Plan", "data": {}}
        with patch("swarmhub.worker.run_harness", side_effect=harness):
            self.worker.execute(self.job("plan", "codex"))
        stage, cwd, app_root = seen[0]
        self.assertTrue(cwd.is_relative_to(self.state / "worktrees"))  # Codex uses projectId instead
        self.assertEqual(app_root, str(self.owner))
        (self.owner / ".gitignore").write_text("")
        git(self.owner, "commit", "-qam", "stop ignoring .claude")
        with patch("swarmhub.worker.run_harness", side_effect=harness):
            self.worker.execute(self.job("review", "claude"))
        self.assertTrue(seen[1][1].is_relative_to(self.state / "worktrees"))  # never visible in the owner's git status
        self.assertFalse((self.owner / ".claude").exists())

    @unittest.skipIf(os.name == "nt", "Executable script fixture requires POSIX shebang")
    def test_codex_app_server_thread_joins_the_existing_project(self):
        codex = self.root / "codex"
        codex.write_text(FAKE_CODEX.format(python=sys.executable, thread=THREAD))
        codex.chmod(0o700)
        projects = codex.with_suffix(".projects")
        projects.write_text(json.dumps([{"id": "p-other", "roots": [{"path": str(self.root / "elsewhere")}]},
                                        {"id": "01a047b9-a011-7890-884c-8d1267581d3d", "name": "Widget", "roots": [{"path": str(self.owner)}]}]))
        def run(mode=""):
            codex.with_suffix(".log").unlink(missing_ok=True)
            codex.with_suffix(".mode").write_text(mode)
            result = run_harness("codex", {"binary": str(codex), "_app_project_root": str(self.owner)}, "Plan it", self.root, "implement", 120)
            log = [json.loads(line) for line in codex.with_suffix(".log").read_text().splitlines()]
            return result, log
        result, log = run()
        self.assertTrue(result["ok"], result)
        self.assertEqual(result["data"]["codex_project_id"], "01a047b9-a011-7890-884c-8d1267581d3d")
        self.assertEqual(log[0]["params"]["capabilities"], {"experimentalApi": True})
        start = [entry for entry in log if entry.get("method") == "thread/start"]
        self.assertEqual([entry["params"].get("projectId") for entry in start], ["01a047b9-a011-7890-884c-8d1267581d3d"])
        result, log = run("project-error")  # older app-server: unassigned, as before
        self.assertTrue(result["ok"], result)
        self.assertNotIn("codex_project_id", result["data"])
        self.assertNotIn("projectId", [entry for entry in log if entry.get("method") == "thread/start"][0]["params"])
        result, log = run("project-refused")  # assignment refused: retried unassigned, still native
        self.assertTrue(result["ok"], result)
        self.assertEqual(result["data"]["transport"], "app-server")
        self.assertEqual([entry["params"].get("projectId") for entry in log if entry.get("method") == "thread/start"],
                         ["01a047b9-a011-7890-884c-8d1267581d3d", None])
        projects.write_text(json.dumps([{"id": "p-other", "roots": [{"path": str(self.root / "elsewhere")}]}]))
        result, log = run()
        self.assertNotIn("projectId", [entry for entry in log if entry.get("method") == "thread/start"][0]["params"])
        result = run_harness("codex", {"binary": str(codex)}, "Plan it", self.root, "implement", 120)  # no owner project
        log = [json.loads(line) for line in codex.with_suffix(".log").read_text().splitlines()]
        self.assertNotIn("project/list", [entry.get("method") for entry in log[-6:]])


if __name__ == "__main__":
    unittest.main()
