"""Kordlet's own job worktrees must never become owner history folders (they crash-looped a worker)."""
import tempfile
import unittest

from swarmhub.controller import Controller
from swarmhub.private_history import kordlet_workspace
from swarmhub import projects, session_history


class HistoryWorktreeTests(unittest.TestCase):
    def test_job_worktrees_and_state_are_recognized(self):
        for path in ("/Users/user/.config/kordlet/worker-state/worktrees/demo/run-1/job-2-attempt-1",
                     "C:\\Users\\user\\Development\\KordletWorktrees\\acceptance\\run-1\\job-2-attempt-1",
                     "/home/user/.config/kordlet/worker-state/managed-sources/repo"):
            self.assertTrue(kordlet_workspace(path), path)
        for path in ("/Users/user/Development/orbit", "C:\\Users\\user\\Development\\orbit", "/Users/user/.codex/worktrees/abc/orbit"):
            self.assertFalse(kordlet_workspace(path), path)

    def test_full_or_worktree_bindings_never_reject_a_heartbeat_and_old_ones_are_cleaned(self):
        with tempfile.TemporaryDirectory() as temp:
            config = {"data_dir": temp, "projects": {"demo": {"authorization": "fixture", "allowed_harnesses": ["codex"],
                      "test_commands": [["true"]], "github_repo": "owner/demo"}},
                      "session_history": {"worker_nodes": {"w": "macbook"}}, "history_worker_projects": {"w": ["demo"]}}
            c = Controller(config)
            try:
                c.register_worker({"id": "w", "machine": "macbook", "projects": ["demo"], "harnesses": ["codex"],
                                   "private_history": True, "private_history_node": "macbook"}, "w")
                for index in range(100):
                    projects.add_history_binding(c, "demo", "macbook", f"/Users/user/work/demo-{index}")
                session_history.record_paths(c, "w", [{"path": "/Users/user/work/demo-extra", "github_repo": "owner/demo"},
                    {"path": "/Users/user/.config/kordlet/worker-state/worktrees/demo/run/job-attempt-1", "github_repo": "owner/demo"}])
                stored = c.store.setting("project_history_bindings", {})["demo"]
                self.assertEqual(len(stored), 100)
                with c.lock, c.store.transaction():
                    stored.append({"machine": "macbook", "path": "/Users/user/.config/kordlet/worker-state/worktrees/demo/run/job-x-attempt-1"})
                    c.store.set_setting("project_history_bindings", {"demo": stored})
            finally:
                c.store.close()
            restarted = Controller(config)
            try:
                paths = [item["path"] for item in restarted.store.setting("project_history_bindings", {})["demo"]]
                self.assertFalse(any("worker-state" in path for path in paths))
                self.assertEqual(len(paths), 100)
            finally:
                restarted.store.close()


if __name__ == "__main__":
    unittest.main()
