"""Real Controller reconciliation transitions; remote GitHub observations are fixtures."""
from copy import deepcopy
import time
import unittest
from unittest.mock import patch

import test_publication_wait as fixtures
from swarmhub.board import get_board
from swarmhub.controller import Conflict
from swarmhub.publication import reconcile


class PublicationReconcileIntegrationTests(unittest.TestCase):
    def setUp(self):
        # Compose helpers without inheriting and rerunning their test methods.
        self.wait = fixtures.PublicationWaitTests()
        self.wait.setUp()
        self.addCleanup(self.wait.doCleanups)
        self.c = self.wait.c
        self.run, self.job = self.wait.ready_merge()
        self.wait.fixture.project["managed"] = True
        self.failure = {"ok": False, "error": "timeout", "summary": "The old publication command timed out",
            "data": {"git": {"base_commit": "c" * 40, "head": "d" * 40},
                     "commands": [{"argv": ["@adapter:github-merge"], "returncode": 124, "error": "timeout"}]}}
        self.wait.complete(self.job, self.failure)
        self.assertEqual(self.c.store.get("runs", self.run["id"])["status"], "blocked")
        self.body = {"job_id": self.job["id"], "pr_number": 17, "idempotency_key": "known-publication"}
        self.row = {"number": 17, "html_url": "https://github.com/owner/repo/pull/17",
            "state": "open", "merged": False, "draft": False,
            "head": {"sha": "d" * 40, "ref": "codex/kordlet/" + self.run["id"], "repo": {"full_name": "owner/repo"}},
            "base": {"ref": "release", "repo": {"full_name": "owner/repo"}}}
        self.target = "c" * 40
        self.reads = []

    def read(self, path):
        self.assertFalse(self.c.lock._is_owned())
        self.assertFalse(self.c.store.db.in_transaction)
        self.reads.append(path)
        if path == "/pulls/17":
            return deepcopy(self.row)
        if path == "/branches/release":
            return {"name": "release", "commit": {"sha": self.target}}
        self.fail("Unexpected GitHub request: " + path)

    def reconcile(self):
        with patch("swarmhub.github_api.GitHubAPI._read", side_effect=self.read):
            return reconcile(self.c, self.run["id"], self.body)

    def assert_unfinished(self):
        run = self.c.store.get("runs", self.run["id"])
        self.assertNotEqual(run["status"], "completed")
        self.assertNotIn("completion", run)
        self.assertNotEqual(get_board(self.c).card(run["card_id"])["lane"], "done")

    def proof(self):
        result = self.wait.success()
        result["data"]["merge"].update(merge_commit="e" * 40, tree="f" * 40)
        return result

    def test_failed_merge_reconcile_claim_and_exact_proof_complete_same_workflow(self):
        parent_id = self.run["continuation"]["source_run_id"]
        original_parent = deepcopy(self.c.store.get("runs", parent_id))
        original_jobs = len(self.c.store.all("jobs", self.run["id"]))
        response = self.reconcile()
        self.assertEqual(response, self.reconcile(), "Lost responses reuse the durable reconcile receipt")
        self.assertEqual(self.reads, ["/pulls/17", "/branches/release"])
        self.assert_unfinished()
        queued = self.c.store.get("jobs", self.job["id"])
        self.assertEqual(queued["status"], "queued")
        self.assertEqual(queued["attempt_history"][-1]["result"], self.failure)
        self.assertEqual(queued["publication_pending"]["pr_number"], 17)
        self.assertEqual(len(self.c.store.all("jobs", self.run["id"])), original_jobs)

        claimed = self.wait.resume()
        self.assertEqual((claimed["id"], claimed["run_id"], claimed["stage"]),
                         (self.job["id"], self.run["id"], "merge"))
        self.assertEqual(claimed["attempt"], self.job["attempt"] + 1)
        self.assertEqual(claimed["publication_pending"]["pr_number"], 17)
        self.assertEqual(claimed["publication_pending"]["phase"], "reconciling")
        self.assertEqual(claimed["workspace"]["expected_commit"], "d" * 40)
        self.assertEqual(claimed["target_branch"], "release")
        self.assert_unfinished()

        self.wait.complete(claimed, self.proof())
        completed = self.c.store.get("runs", self.run["id"])
        self.assertEqual(completed["status"], "completed")
        self.assertEqual(completed["completion"]["action"], "merge")
        self.assertEqual(get_board(self.c).card(completed["card_id"])["lane"], "done")
        self.assertEqual(self.c.store.get("runs", parent_id), original_parent)
        publication = self.c.get_run(parent_id)["publication"]
        self.assertEqual((publication["run_id"], publication["source_head"], publication["integrated_head"]),
                         (self.run["id"], "b" * 40, "d" * 40))

    def test_already_merged_remote_read_still_requires_enrolled_worker_proof(self):
        self.row.update(merged=True, state="closed", merge_commit_sha="e" * 40)
        self.target = "e" * 40
        self.reconcile()
        self.assertEqual(self.reads, ["/pulls/17"])
        self.assert_unfinished()
        claimed = self.wait.resume()
        self.assertEqual(claimed["publication_pending"]["pr_number"], 17)
        self.assert_unfinished()
        self.wait.complete(claimed, self.proof())
        self.assertEqual(self.c.store.get("runs", self.run["id"])["completion"]["action"], "merge")

    def test_changed_current_test_command_refuses_reconciliation(self):
        self.wait.fixture.project["test_commands"] = [["@python", "different-check.py"]]
        with self.assertRaises(Conflict):
            self.reconcile()
        self.assert_unfinished()
        self.assertEqual(self.c.store.get("jobs", self.job["id"])["status"], "failed")

    def test_current_verify_only_project_policy_cannot_resume_old_merge(self):
        self.wait.fixture.project["completion_action"] = "verify"
        # Static enrollment may retain the adapter for later explicit publication.
        self.assertTrue(self.wait.fixture.project["merge_enabled"])
        with self.assertRaises(Conflict):
            self.reconcile()
        self.assert_unfinished()

    def test_nonapproved_review_refuses_reconciliation(self):
        review = self.c.store.get("jobs", self.run["review_job_id"])
        review["result"]["summary"] = '{"approved":false,"summary":"Changes are required"}'
        self.c.store.put("jobs", review)
        with self.assertRaises(Conflict):
            self.reconcile()
        self.assert_unfinished()

    def test_failed_test_receipt_refuses_reconciliation(self):
        test = self.c.store.get("jobs", self.run["tested_job_id"])
        test["status"] = "failed"
        self.c.store.put("jobs", test)
        with self.assertRaises(Conflict):
            self.reconcile()
        self.assert_unfinished()

    def test_revoked_repository_scope_refuses_reconciliation(self):
        worker = self.c.store.get("workers", "worker")
        worker["publication_scopes"] = [{"repo": "other/repo", "branches": ["release"], "policy": "pull_request"}]
        self.c.store.put("workers", worker)
        with self.assertRaises(Conflict):
            self.reconcile()
        self.assert_unfinished()

    def test_revoked_target_and_moved_remote_base_cannot_resume(self):
        self.target = "e" * 40
        with self.assertRaisesRegex(Conflict, "Destination changed"):
            self.reconcile()
        self.target = "c" * 40
        self.wait.fixture.project["merge_branches"] = ["main"]
        with self.assertRaises(Conflict):
            self.reconcile()
        self.assert_unfinished()

    def test_scope_revoked_after_reconciliation_prevents_claim(self):
        self.reconcile()
        worker = self.c.store.get("workers", "worker")
        worker["publication_scopes"] = []
        self.c.store.put("workers", worker)
        self.assertIsNone(self.wait.resume())
        self.assert_unfinished()

    def test_authority_revoked_between_claim_transactions_prevents_lease(self):
        self.reconcile()
        eligible = self.c._eligible
        revoked = False

        def revoke_after_preparation(job, run, workers, jobs):
            nonlocal revoked
            candidates = eligible(job, run, workers, jobs)
            if job.get("publication_pending") and jobs and not revoked:
                revoked = True
                self.wait.fixture.project["merge_enabled"] = False
            return candidates

        with patch.object(self.c, "_eligible", side_effect=revoke_after_preparation):
            self.assertIsNone(self.wait.resume())
        self.assertTrue(revoked, "The test must revoke permission after the first authority check")
        self.assertNotEqual(self.c.store.get("jobs", self.job["id"])["status"], "running")
        self.assert_unfinished()

    def test_temporarily_offline_publisher_waits_without_losing_known_pr(self):
        self.reconcile()
        self.c.register_worker({"id": "other", "machine": "another-machine", "projects": ["demo"],
                                "harnesses": ["codex", "claude"]}, "other")
        worker = self.c.store.get("workers", "worker")
        worker["last_seen"] = time.time() - 120
        self.c.store.put("workers", worker)
        self.assertIsNone(self.c.claim("other")["job"])
        queued = self.c.store.get("jobs", self.job["id"])
        self.assertEqual(queued["status"], "queued")
        self.assertEqual(queued["publication_pending"]["pr_number"], 17)
        self.assert_unfinished()
        self.c.heartbeat("worker", {})
        self.assertEqual(self.c.claim("worker")["job"]["id"], self.job["id"])

    def test_substituted_pr_or_unverified_success_never_marks_done(self):
        self.reconcile()
        claimed = self.wait.resume()
        proof = self.proof()
        proof["data"]["merge"].update(pr_number=18, pr_url="https://github.com/owner/repo/pull/18")
        self.wait.complete(claimed, proof)
        self.assert_unfinished()
        self.assertEqual(self.c.store.get("runs", self.run["id"])["status"], "blocked")

    def test_missing_github_verification_never_marks_done(self):
        self.reconcile()
        claimed = self.wait.resume()
        proof = self.proof()
        proof["data"]["merge"].pop("verified_via")
        self.wait.complete(claimed, proof)
        self.assert_unfinished()

    def exhausted_polling(self, *, expired=False, merged=True):
        stored = self.c.store.get("jobs", self.job["id"])
        # Only accelerate the durable budget; source, checks and review above are
        # genuine Controller transitions and remain unmodified.
        clock = time.time()
        stored["publication_pending"] = self.wait.pending(self.job)["data"]["publication_pending"]
        stored["publication_polling"] = {"first_pending_at": clock - 10801 if expired else clock - 500,
                                        "deadline": clock - 1 if expired else clock + 10000,
                                        "polls": 50 if expired else 90}
        self.c.store.put("jobs", stored)
        if merged:
            self.row.update(merged=True, state="closed", merge_commit_sha="e" * 40)
        return deepcopy(stored["publication_polling"])

    def test_merged_after_deadline_gets_one_bounded_verification_without_budget_reset(self):
        original = self.exhausted_polling(expired=True)
        self.reconcile()
        queued = self.c.store.get("jobs", self.job["id"])
        self.assertEqual(queued["publication_polling"], original)
        self.assertTrue(queued["operator_verification_used"])
        self.assertTrue(queued["publication_verification_only"])
        self.assertLessEqual(queued["operator_verification_until"] - time.time(), 300)
        self.assert_unfinished()
        claimed = self.c.claim("worker")["job"]
        self.assertEqual(claimed["id"], self.job["id"])
        self.assertLessEqual(claimed["limits"]["timeout_s"], 300)
        self.assertEqual(claimed["publication_pending"]["pr_number"], 17)
        self.wait.complete(claimed, self.proof())
        self.assertEqual(self.c.store.get("runs", self.run["id"])["completion"]["action"], "merge")

    def test_one_verification_pending_result_cannot_restart_polling_or_renew_allowance(self):
        original = self.exhausted_polling()
        self.reconcile()
        claimed = self.c.claim("worker")["job"]
        self.wait.complete(claimed, self.wait.pending(claimed))
        stopped = self.c.store.get("jobs", self.job["id"])
        self.assertEqual(stopped["status"], "blocked")
        self.assertEqual(stopped["publication_polling"], original)
        self.assert_unfinished()
        self.body["idempotency_key"] = "another-key-cannot-renew-verification"
        with self.assertRaises(Conflict):
            self.reconcile()
        self.assertIsNone(self.c.claim("worker")["job"])

    def test_exhausted_open_pr_cannot_start_an_owner_verification(self):
        original = self.exhausted_polling(merged=False)
        with self.assertRaises(Conflict):
            self.reconcile()
        stopped = self.c.store.get("jobs", self.job["id"])
        self.assertEqual(stopped["publication_polling"], original)
        self.assertFalse(stopped.get("operator_verification_used"))
        self.assert_unfinished()

    def test_cap_only_verification_window_expires_before_original_deadline(self):
        original = self.exhausted_polling()
        self.reconcile()
        queued = self.c.store.get("jobs", self.job["id"])
        future = queued["operator_verification_until"] + 1
        self.assertLess(future, original["deadline"], "Exercise the poll-cap case independently of time expiry")
        with patch("swarmhub.controller.time.time", return_value=future):
            self.c.heartbeat("worker", {})
            self.assertIsNone(self.c.claim("worker")["job"])
        self.assertEqual(self.c.store.get("jobs", self.job["id"])["status"], "blocked")
        self.assert_unfinished()


if __name__ == "__main__":
    unittest.main()
