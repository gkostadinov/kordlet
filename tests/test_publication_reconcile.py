"""Owner reconciliation reads exact remote identity before scheduling any writes."""
from copy import deepcopy
import tempfile
import unittest
from unittest.mock import Mock, patch

from swarmhub.controller import Controller, Conflict
from swarmhub.publication import reconcile


class PublicationReconcileTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory(); self.addCleanup(temporary.cleanup)
        self.c = Controller({"data_dir": temporary.name, "projects": {"demo": {
            "authorization": "Isolated publication fixture", "github_repo": "owner/repo"}}})
        self.addCleanup(self.c.store.close)
        self.run = {"id": "run-fixture", "project": "demo", "status": "blocked", "cycle": 0, "base_commit": "a" * 40}
        self.job = {"id": "job-fixture", "run_id": self.run["id"], "project": "demo", "stage": "merge",
            "status": "failed", "attempt": 1, "cycle": 0, "target_branch": "release", "result_hash": "old-result",
            "result": {"ok": False, "data": {"commands": [{"returncode": 1}]}}}
        self.c.store.put("runs", self.run); self.c.store.put("jobs", self.job)
        self.c._workspace = Mock(return_value={"expected_commit": "b" * 40})
        self.c._publication_wait = Mock(return_value=True)
        self.body = {"job_id": self.job["id"], "pr_number": 7, "idempotency_key": "reconcile-known-pr"}
        self.row = {"number": 7, "html_url": "https://github.com/owner/repo/pull/7", "merged": False,
            "state": "open", "draft": False,
            "head": {"sha": "b" * 40, "ref": "codex/kordlet/run-fixture", "repo": {"full_name": "owner/repo"}},
            "base": {"ref": "release", "repo": {"full_name": "owner/repo"}}}

    def read(self, path):
        self.assertFalse(self.c.store.db.in_transaction)
        self.assertFalse(self.c.lock._is_owned(), "Remote metadata cannot block the controller state lock")
        if path == "/pulls/7": return deepcopy(self.row)
        if path == "/branches/release": return {"name": "release", "commit": {"sha": "a" * 40}}
        self.fail("Unexpected remote read " + path)

    def test_known_open_pr_uses_trusted_read_and_keeps_original_failed_command_evidence(self):
        with patch("swarmhub.github_api.GitHubAPI._read", side_effect=self.read) as remote:
            response = reconcile(self.c, self.run["id"], self.body)
            self.assertEqual(reconcile(self.c, self.run["id"], self.body), response)
            self.assertEqual(remote.call_count, 2, "Lost responses reuse the durable scheduling receipt")
        self.assertEqual(response["next_attempt"], 2)
        args = self.c._publication_wait.call_args
        self.assertTrue(args.kwargs["operator"])
        evidence = args.args[2]["data"]
        self.assertEqual(evidence["publication_pending"]["reconciled_via"], "github_api")
        self.assertNotIn("commands", evidence, "Reconciliation must never invent passed commands")
        self.assertEqual(self.c.store.get("jobs", self.job["id"])["result"], self.job["result"])
        with self.assertRaises(Conflict):
            reconcile(self.c, self.run["id"], {**self.body, "pr_number": 8})

    def test_changed_target_requires_integration_and_fresh_tests(self):
        def changed(path):
            return {"name": "release", "commit": {"sha": "c" * 40}} if path.startswith("/branches/") else self.read(path)
        with patch("swarmhub.github_api.GitHubAPI._read", side_effect=changed), self.assertRaisesRegex(Conflict, "integrate and retest"):
            reconcile(self.c, self.run["id"], self.body)
        self.c._publication_wait.assert_not_called()

    def test_retarged_fork_closed_and_unknown_pr_never_schedule_publication(self):
        original = deepcopy(self.row)
        for mutation in ("target", "source", "fork", "closed", "unknown", "url"):
            self.row = deepcopy(original)
            if mutation == "target": self.row["base"]["ref"] = "main"
            if mutation == "source": self.row["head"]["ref"] = "another-run"
            if mutation == "fork": self.row["head"]["repo"]["full_name"] = "foreign/repo"
            if mutation == "closed": self.row["state"] = "closed"
            if mutation == "unknown": self.row["merged"] = None
            if mutation == "url": self.row["html_url"] = "https://untrusted.example/pr/7"
            with self.subTest(mutation=mutation), patch("swarmhub.github_api.GitHubAPI._read", side_effect=self.read), self.assertRaises(Conflict):
                reconcile(self.c, self.run["id"], self.body)
        self.c._publication_wait.assert_not_called()

    def test_source_changes_while_reading_do_not_replay_publication(self):
        def race(path):
            row = self.read(path)
            job = deepcopy(self.job); job["result_hash"] = "new-result"
            self.c.store.put("jobs", job)
            return row
        with patch("swarmhub.github_api.GitHubAPI._read", side_effect=race), self.assertRaisesRegex(Conflict, "changed during"):
            reconcile(self.c, self.run["id"], self.body)
        self.c._publication_wait.assert_not_called()

    def test_actual_merged_pr_queues_independent_tree_verification_without_claiming_done(self):
        self.row.update(merged=True, state="closed", merge_commit_sha="d" * 40)
        with patch("swarmhub.github_api.GitHubAPI._read", side_effect=self.read) as remote:
            response = reconcile(self.c, self.run["id"], self.body)
        self.assertEqual(remote.call_count, 1)
        self.assertEqual(response["status"], "merging")
        self.assertEqual(self.c.store.get("runs", self.run["id"])["status"], "blocked")
        self.assertNotIn("merge", self.c._publication_wait.call_args.args[2]["data"])

    def test_owner_cannot_supply_preflight_evidence_and_current_gates_remain_authoritative(self):
        with self.assertRaises(ValueError):
            reconcile(self.c, self.run["id"], {**self.body, "reconciled_via": "github_api"})
        self.c._publication_wait.return_value = False
        with patch("swarmhub.github_api.GitHubAPI._read", side_effect=self.read), self.assertRaisesRegex(Conflict, "current enrollment"):
            reconcile(self.c, self.run["id"], self.body)
        self.assertFalse(self.c.store.setting("publication-reconcile:missing"))


if __name__ == "__main__":
    unittest.main()
