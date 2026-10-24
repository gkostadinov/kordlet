"""Independent worker checks for bounded, current CI failure receipts."""
from copy import deepcopy
import base64
import hashlib
import json
import time
import unittest
from unittest.mock import patch

from swarmhub.worker import WorkerError
from swarmhub.github_api import GitHubUnavailable
from tests import test_publication_pending as pending_fixtures
from tests import test_worker as worker_fixtures
from tests import test_ci_recovery as ci_fixtures


class CIWorkerReceiptTests(unittest.TestCase):
    def setUp(self):
        self.fixture = pending_fixtures.PendingWorkerTests(); self.fixture.setUp()
        self.addCleanup(self.fixture.doCleanups)
        self.worker, self.root, self.head = self.fixture.worker, self.fixture.root, self.fixture.head
        self.local, self.job = self.fixture.local, self.fixture.job
        self.local["ci_autofix"] = True
        self.job.update(id="job-ci", run_id="run-fixture", ci_autofix=True)
        self.job["workspace"]["base_commit"] = "b" * 40
        self.job["project_config"] = deepcopy(self.local)
        (self.root / "merge-pending.json").unlink()
        self.receipt = {"failed": True, "pr_number": 7, "pr_url": "https://github.com/owner/repo/pull/7",
            "head": self.head, "target_branch": "release", "target_head": "b" * 40,
            "source_branch": "codex/kordlet/run-fixture", "checks": [
                {"id": 42, "name": "Windows tests", "conclusion": "failure", "run_id": 12, "job_id": 34}],
            "diagnostics": [{"check_id": 42, "text": "Assertion failed: expected ready, actual pending. https://private.invalid/log?token=not-a-real-token"}],
            "observed_at": time.time()}
        check = {"id": 42, "head_sha": self.head, "status": "completed", "conclusion": "failure",
                 "details_url": "https://github.com/owner/repo/actions/runs/12/job/34"}
        self.rows = {
            "/pulls/7": {"number": 7, "state": "open", "merged": False, "draft": False,
                "head": {"sha": self.head, "ref": "codex/kordlet/run-fixture", "repo": {"full_name": "owner/repo"}},
                "base": {"ref": "release", "repo": {"full_name": "owner/repo"}}},
            "/branches/release": {"name": "release", "commit": {"sha": "b" * 40}},
            "/commits/" + self.head + "/check-runs?filter=latest&per_page=100&page=1": {"total_count": 1, "check_runs": [deepcopy(check)]},
            "/commits/" + self.head + "/status?per_page=100&page=1": {"sha": self.head, "total_count": 1, "state": "success", "statuses": [{"state": "success"}]},
            "/check-runs/42": check,
            "/actions/jobs/34": {"id": 34, "run_id": 12, "head_sha": self.head, "status": "completed", "conclusion": "failure", "run_attempt": 2,
                "check_run_url": "https://api.github.com/repos/owner/repo/check-runs/42"},
            "/actions/runs/12": {"id": 12, "head_sha": self.head, "status": "completed", "conclusion": "failure", "run_attempt": 2}}
        self.fixture.remote.return_value._read.side_effect = lambda path: deepcopy(self.rows[path])
        self.write()

    def write(self):
        (self.root / "merge-ci-failed.json").write_text(json.dumps(self.receipt))

    def execute(self):
        return self.worker._command_stage(self.job, self.root, self.local, lambda: False, lambda *_: None)

    def test_zero_exit_command_and_fresh_independent_source_check_adopt_only_failed_ci_receipt(self):
        result = self.execute()
        self.assertFalse(result["ok"]); self.assertEqual(result["error"], "ci_failed")
        self.assertEqual(result["data"]["commands"], [{"argv": ["enrolled-helper"], "returncode": 0, "duration_s": .1, "error": None}])
        proof = result["data"]["ci_failure"]
        self.assertEqual(proof["verified_via"], "github_api"); self.assertEqual(proof["head"], self.head)
        self.assertEqual(proof["checks"][0]["job_id"], 34)
        self.assertNotIn("https://", proof["diagnostics"][0]["text"])
        self.assertNotIn("merge", result["data"]); self.assertNotIn("publication_pending", result["data"])
        self.assertEqual(self.fixture.process.call_args.kwargs["env"]["KORDLET_CI_AUTOFIX"], "1")
        self.fixture.remote.return_value.merged_pull_request.assert_not_called()

    def test_unknown_nonzero_or_timed_out_command_never_adopts_a_stale_ci_file(self):
        for error, returncode in ((None, 1), ("timeout", 0), ("outcome_unknown", None)):
            self.fixture.process.return_value = {"returncode": returncode, "error": error, "duration_s": .1}
            with self.subTest(error=error, returncode=returncode):
                result = self.execute()
                self.assertFalse(result["ok"]); self.assertNotIn("ci_failure", result["data"])
        self.fixture.remote.return_value._read.assert_not_called()

    def test_owner_and_local_opt_out_cannot_be_overridden_by_the_command_receipt(self):
        for flag in ("job", "local"):
            self.job["ci_autofix"] = flag != "job"; self.local["ci_autofix"] = flag != "local"
            with self.subTest(flag=flag), self.assertRaises(WorkerError): self.execute()
            self.assertEqual(self.fixture.process.call_args.kwargs["env"]["KORDLET_CI_AUTOFIX"], "0")
        self.fixture.remote.return_value._read.assert_not_called()

    def test_private_publisher_enrollment_and_terminal_policy_are_required_before_commands(self):
        original = deepcopy(self.local)
        for changes in ({"merge_policy": "never"}, {"github_repo": "other/repo"}, {"merge_commands": [["untrusted-replacement"]]}, {"merge_enabled": False}, {"merge_branches": ["other"]}):
            self.local.clear(); self.local.update({**deepcopy(original), **changes})
            with self.subTest(changes=changes), self.assertRaises(WorkerError): self.execute()
        self.fixture.process.assert_not_called(); self.fixture.remote.return_value._read.assert_not_called()

    def test_known_pr_must_remain_open_unmerged_and_exact_in_both_repositories(self):
        original = deepcopy(self.rows["/pulls/7"])
        variants = [{**original, "merged": True}, {**original, "state": "closed"}, {**original, "draft": True},
            {**original, "number": 8}, {**original, "head": {**original["head"], "sha": "c" * 40}},
            {**original, "head": {**original["head"], "ref": "other-source"}},
            {**original, "base": {**original["base"], "ref": "main"}},
            *[{**original, side: {**original[side], "repo": {"full_name": "other/repo"}}} for side in ("head", "base")]]
        for row in variants:
            self.rows["/pulls/7"] = row
            with self.subTest(row=row), self.assertRaises(WorkerError) as failure: self.execute()
            self.assertEqual(failure.exception.category, "integrity")

    def test_receipt_scope_timestamp_or_pinned_pr_changes_are_rejected(self):
        original = deepcopy(self.receipt)
        self.job["publication_pending"] = deepcopy(self.fixture.pending)
        for changes in ({"pr_number": 8, "pr_url": "https://github.com/owner/repo/pull/8"}, {"head": "c" * 40},
            {"target_branch": "main"}, {"source_branch": "other-branch"}, {"observed_at": time.time() - 121},
            {"verified_via": "agent_claim", "untrusted_commands": [["do-not-run"]]}):
            self.receipt = {**deepcopy(original), **changes}; self.write()
            with self.subTest(changes=changes), self.assertRaises(WorkerError): self.execute()
        self.fixture.remote.return_value._read.assert_not_called()

    def test_current_source_target_and_check_job_identity_must_match(self):
        original = deepcopy(self.rows)
        cases = [("/branches/release", {"name": "release", "commit": {"sha": "d" * 40}}),
            ("/check-runs/42", {**original["/check-runs/42"], "head_sha": "d" * 40}),
            ("/actions/jobs/34", {**original["/actions/jobs/34"], "run_id": 99}),
            ("/actions/jobs/34", {**original["/actions/jobs/34"], "check_run_url": "https://api.github.com/repos/other/repo/check-runs/42"}),
            ("/actions/runs/12", {**original["/actions/runs/12"], "head_sha": "d" * 40})]
        for path, row in cases:
            self.rows = {**deepcopy(original), path: row}
            with self.subTest(path=path, row=row), self.assertRaises(WorkerError): self.execute()

    def test_stale_failed_attempt_waits_only_on_the_same_reverified_open_pr(self):
        original = deepcopy(self.rows)
        path = "/actions/runs/12"
        for change in ({"conclusion": "success"}, {"status": "in_progress", "conclusion": None}, {"run_attempt": 3}):
            self.rows = {**deepcopy(original), path: {**original[path], **change}}
            with self.subTest(change=change): self.assert_same_pr_wait(self.execute())
        latest = "/commits/" + self.head + "/check-runs?filter=latest&per_page=100&page=1"
        for checks in ([{**original["/check-runs/42"], "id": 99, "conclusion": "success"}],
            [original["/check-runs/42"], {"id": 99, "head_sha": self.head, "status": "in_progress", "conclusion": None}]):
            self.rows = {**deepcopy(original), latest: {"total_count": len(checks), "check_runs": checks}}
            with self.subTest(checks=checks): self.assert_same_pr_wait(self.execute())
        self.rows = {**deepcopy(original), "/check-runs/42": {**original["/check-runs/42"], "conclusion": "success"}}
        self.assert_same_pr_wait(self.execute())

    def assert_same_pr_wait(self, result):
        self.assertFalse(result["ok"]); self.assertEqual(result["error"], "publication_pending")
        self.assertEqual(result["data"]["publication_pending"], self.fixture.pending)
        self.assertNotIn("ci_failure", result["data"]); self.assertNotIn("merge", result["data"])
        self.fixture.remote.return_value.merged_pull_request.assert_not_called()

    def test_rerun_race_never_waits_on_retargeted_replaced_merged_or_new_base_source(self):
        original = deepcopy(self.rows)
        latest = "/commits/" + self.head + "/check-runs?filter=latest&per_page=100&page=1"
        self.rows[latest] = {"total_count": 1, "check_runs": [{"id": 99, "head_sha": self.head, "status": "in_progress", "conclusion": None}]}
        for changed in ("target", "head", "ref", "repo", "merged", "branch"):
            counts = {}; rows = deepcopy(self.rows)
            def read(path):
                counts[path] = counts.get(path, 0) + 1
                row = deepcopy(rows[path])
                if path == "/pulls/7" and counts[path] > 1:
                    if changed == "target": row["base"]["ref"] = "other-target"
                    if changed == "head": row["head"]["sha"] = "c" * 40
                    if changed == "ref": row["head"]["ref"] = "other-ref"
                    if changed == "repo": row["head"]["repo"]["full_name"] = "other/repo"
                    if changed == "merged": row.update(merged=True, state="closed")
                if path == "/branches/release" and counts[path] > 1 and changed == "branch": row["commit"]["sha"] = "c" * 40
                return row
            self.fixture.remote.return_value._read.side_effect = read
            with self.subTest(changed=changed), self.assertRaises(WorkerError): self.execute()
        self.rows = original

    def test_command_cannot_change_the_tested_checkout_and_still_supply_a_failure_receipt(self):
        for head, dirty in (("d" * 40, ""), (self.head, " M feature.py")):
            self.worker._git.side_effect = lambda cwd, *args, **kwargs: pending_fixtures.SimpleResult(head if args == ("rev-parse", "HEAD") else dirty if args[:1] == ("status",) else "")
            with self.subTest(head=head, dirty=dirty), self.assertRaises(WorkerError): self.execute()
        self.fixture.remote.return_value._read.assert_not_called()

    def test_forged_merged_result_cannot_override_the_actual_open_failed_pr(self):
        (self.root / "merge-result.json").write_text(json.dumps({"merged": True, "head": self.head,
            "target_branch": "release", "pr_number": 7, "verified_via": "agent_claim"}))
        self.fixture.remote.return_value.merged_pull_request.side_effect = GitHubUnavailable("Known PR is open and unmerged")
        with self.assertRaises(GitHubUnavailable): self.execute()
        self.fixture.remote.return_value.merged_pull_request.assert_called_once_with(7, "release", self.head)

    def test_current_nonrepairable_check_conclusions_require_attention_not_source_repair(self):
        latest = "/commits/" + self.head + "/check-runs?filter=latest&per_page=100&page=1"
        failure = deepcopy(self.rows["/check-runs/42"])
        for conclusion in ("cancelled", "timed_out", "action_required", "stale", None, "unknown"):
            self.rows[latest] = {"total_count": 2, "check_runs": [failure,
                {"id": 99, "head_sha": self.head, "status": "completed", "conclusion": conclusion}]}
            with self.subTest(conclusion=conclusion), self.assertRaises(WorkerError): self.execute()

    def test_external_statuses_are_independently_current_complete_and_successful(self):
        path = "/commits/" + self.head + "/status?per_page=100&page=1"
        for state in ("failure", "error"):
            self.rows[path] = {"sha": self.head, "total_count": 1, "state": state, "statuses": [{"state": state}]}
            with self.subTest(state=state), self.assertRaises(WorkerError): self.execute()
        self.rows[path] = {"sha": self.head, "total_count": 2, "state": "success", "statuses": [{"state": "success"}]}
        with self.assertRaises(WorkerError): self.execute()
        self.rows[path] = {"sha": "d" * 40, "total_count": 1, "state": "success", "statuses": [{"state": "success"}]}
        with self.assertRaises(WorkerError): self.execute()
        self.rows[path] = {"sha": self.head, "total_count": 0, "state": "pending", "statuses": []}
        self.assertEqual(self.execute()["error"], "ci_failed", "Empty aggregate pending does not imply a running check")
        self.rows[path] = {"sha": self.head, "total_count": 1, "state": "pending", "statuses": [{"state": "pending"}]}
        self.assert_same_pr_wait(self.execute())


class CIWorkerSourceProgressTests(unittest.TestCase):
    def setUp(self):
        self.fixture = worker_fixtures.WorkerTests(); self.fixture.setUp(); self.addCleanup(self.fixture.tearDown)
        self.worker = self.fixture.worker()
        self.original_tests = (self.fixture.repo / "check.py").read_bytes()
        self.prior = self.fixture.implement(self.worker, self.fixture.job("job-original"), "a.txt", "alpha")

    def test_unchanged_source_stops_automatic_publication_and_retains_the_real_git_checkpoint(self):
        job = self.fixture.job("job-ci-no-progress", bundles=[self.prior["bundle"]], ci_source_repair_required=True)
        with patch("swarmhub.worker.run_harness", return_value={"ok": True, "summary": "No change needed", "data": {}}):
            result = self.worker.execute(job)
        self.assertFalse(result["ok"]); self.assertEqual(result["error"], "ci_no_source_progress")
        proof = result["data"]["ci_source_progress"]
        self.assertFalse(proof["changed"]); self.assertEqual(proof["starting_tree"], proof["final_tree"])
        git = result["data"]["git"]; self.assertEqual(git["head"], self.prior["head"])
        artifact = self.fixture.artifacts[git["bundle"]["id"]]
        self.assertEqual(hashlib.sha256(base64.b64decode(artifact["data"])).hexdigest(), git["bundle"]["sha256"])
        self.assertEqual((self.fixture.repo / "check.py").read_bytes(), self.original_tests)
        self.assertNotIn("merge", result["data"])

    def test_genuine_feature_progress_retains_original_test_contract_and_bundle(self):
        job = self.fixture.job("job-ci-real-progress", bundles=[self.prior["bundle"]], ci_source_repair_required=True)
        job["prompt"] = "Fix feature behavior; do not weaken, disable or skip tests."
        def provider(*args, **kwargs):
            self.assertIn("do not weaken, disable or skip tests", args[2])
            self.assertEqual((args[3] / "check.py").read_bytes(), self.original_tests)
            (args[3] / "a.txt").write_text("alpha with genuine source correction")
            return {"ok": True, "summary": "Corrected feature behavior", "data": {}}
        with patch("swarmhub.worker.run_harness", side_effect=provider): result = self.worker.execute(job)
        self.assertTrue(result["ok"], result)
        proof = result["data"]["ci_source_progress"]
        self.assertTrue(proof["changed"]); self.assertNotEqual(proof["starting_tree"], proof["final_tree"])
        self.assertNotEqual(result["data"]["git"]["head"], self.prior["head"])
        self.assertIn(result["data"]["git"]["bundle"]["id"], self.fixture.artifacts)
        self.assertEqual((self.fixture.repo / "check.py").read_bytes(), self.original_tests)
        self.assertEqual(self.fixture.git(self.fixture.repo, "status", "--porcelain"), "")


class CIImmutableOutcomeTests(unittest.TestCase):
    def setUp(self):
        self.fixture = ci_fixtures.CIRecoveryTests(); self.fixture.setUp(); self.addCleanup(self.fixture.doCleanups)
        self.c, self.board = self.fixture.c, self.fixture.board

    def expire_and_opt_out_after_lease(self):
        from swarmhub.ci_recovery import WINDOW
        root_id = self.fixture.root["id"]
        with self.c.store.transaction():
            state = self.c.store.setting("ci_recovery:" + root_id)
            state["first_failure_at"] = time.time() - WINDOW - 1
            self.c.store.set_setting("ci_recovery:" + root_id, state)
        self.board.update_card(self.fixture.root["card_id"], {"ci_autofix": False})

    def test_already_leased_exact_merge_remains_fact_after_ci_opt_out_and_deadline(self):
        child = self.fixture.start(); merge = self.fixture.drive_to_merge(child)
        before = len(self.c.store.all("jobs"))
        self.expire_and_opt_out_after_lease()
        self.fixture.f.project.update(merge_enabled=False, completion_action="verify", merge_commands=[["changed-owner-policy"]])
        response = self.fixture.complete(merge, self.fixture.merge_success(merge))
        self.assertTrue(response["ok"])
        root = self.c.store.get("runs", self.fixture.root["id"])
        self.assertEqual(root["status"], "completed"); self.assertEqual(root["completion"]["via_run_id"], child["id"])
        self.assertEqual(root["completion"]["head"], "f" * 40)
        self.assertEqual(self.c.store.get("runs", child["id"])["status"], "completed")
        self.assertEqual(len(self.c.store.all("jobs")), before); self.assertIsNone(self.c.claim("worker")["job"])
        self.assertNotIn("publication_lease_context", json.dumps(self.c.get_run(child["id"])))

    def test_policy_change_does_not_make_a_wrong_head_receipt_successful(self):
        child = self.fixture.start(); merge = self.fixture.drive_to_merge(child)
        self.expire_and_opt_out_after_lease()
        result = self.fixture.merge_success(merge)
        result["data"]["git"]["head"] = "a" * 40
        result["data"]["merge"]["head"] = "a" * 40
        self.fixture.complete(merge, result)
        self.assertEqual(self.c.store.get("jobs", merge["id"])["status"], "failed")
        self.assertNotEqual(self.c.store.get("runs", self.fixture.root["id"])["status"], "completed")
        self.assertNotIn("completion", self.c.store.get("runs", child["id"]))

    def test_original_chat_question_uses_repaired_source_and_own_artifact_namespace(self):
        child = self.fixture.start(); merge = self.fixture.drive_to_merge(child)
        self.expire_and_opt_out_after_lease()
        self.fixture.complete(merge, self.fixture.merge_success(merge))
        root = self.c.store.get("runs", self.fixture.root["id"])
        original_base, original_head = root["base_commit"], root["verified_commit"]
        original_jobs = deepcopy(self.c.store.all("jobs", root["id"]))
        self.c.config["evidence_answer_workers"] = []
        response = self.c.message(root["id"], {"kind": "question", "text": "Which code changed in the repaired implementation?", "idempotency_key": "inspect-delegated-source"})
        saved = self.c.store.get("jobs", response["job"]["id"])
        self.assertEqual(saved["delegated_source"]["source_run_id"], child["id"])
        self.assertEqual(saved["delegated_source"]["head"], "f" * 40)
        bundle = saved["delegated_source"]["bundle"]
        metadata = self.c._artifact_meta(bundle["id"])
        self.assertEqual((metadata["run_id"], metadata["job_id"]), (root["id"], saved["id"]))
        self.assertEqual(metadata["provenance"]["source_run_id"], child["id"])
        child_test = self.c.store.get("jobs", self.c.store.get("runs", child["id"])["tested_job_id"])
        wrong_namespace = deepcopy(saved)
        wrong_namespace["delegated_source"]["bundle"]["id"] = child_test["result"]["data"]["git"]["bundle"]["id"]
        with self.assertRaisesRegex(ValueError, "integrity"):
            self.c._workspace(wrong_namespace, root)
        claimed = self.c.claim("worker")["job"]
        self.assertEqual(claimed["id"], saved["id"])
        self.assertEqual(claimed["workspace"]["base_commit"], "e" * 40)
        self.assertEqual(claimed["workspace"]["expected_commit"], "f" * 40)
        self.assertEqual(claimed["workspace"]["bundles"], [bundle])
        for base, head in ((original_base, original_head), ("e" * 40, original_head)):
            with self.subTest(base=base, head=head), self.assertRaises(ValueError):
                self.c._validate_git(claimed, {"ok": True, "data": {"git": {"base_commit": base, "head": head}}})
        self.fixture.complete(claimed, {"ok": True, "summary": "Read the actual repaired source", "data": {"git": {"base_commit": "e" * 40, "head": "f" * 40}}})
        after = self.c.store.get("runs", root["id"])
        self.assertEqual((after["base_commit"], after["verified_commit"]), (original_base, original_head))
        self.assertEqual(after["status"], "completed")
        for original in original_jobs: self.assertEqual(self.c.store.get("jobs", original["id"]), original)
        self.assertTrue(any(message.get("text") == "Read the actual repaired source" for message in self.c.store.all("messages", root["id"])))


if __name__ == "__main__": unittest.main()
