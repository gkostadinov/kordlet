"""Bounded Actions diagnostics are linked to the exact failed check and source."""
from copy import deepcopy
import json
import subprocess
import sys
import unittest
from unittest.mock import patch

import test_publication_pending as fixtures
from scripts.merge_github_pr import MergeBlocked, error_windows, job_log


class CIHelperTests(unittest.TestCase):
    def setUp(self):
        self.f = fixtures.DeferredHelperTests(); self.f.setUp(); self.addCleanup(self.f.doCleanups)
        self.f.env.update(KORDLET_CI_AUTOFIX="1", KORDLET_PUBLICATION_PR_NUMBER="7")
        self.f.row["head"].update(ref="codex/kordlet/run-fixture", repo={"full_name": "owner/repo"})
        self.f.row["base"]["repo"] = {"full_name": "owner/repo"}
        self.check = {"id": 71, "name": "Engine Windows", "head_sha": self.f.head, "status": "completed", "conclusion": "failure",
            "details_url": "https://github.com/owner/repo/actions/runs/90/job/800", "output": {"summary": None, "text": None}}
        self.f.checks = [self.check]
        self.workflow = {"id": 90, "head_sha": self.f.head, "status": "completed", "conclusion": "failure", "run_attempt": 1}
        self.job = {"id": 800, "run_id": 90, "head_sha": self.f.head, "status": "completed", "conclusion": "failure", "run_attempt": 1,
            "check_run_url": "https://api.github.com/repos/owner/repo/check-runs/71"}
        original = self.f.api
        def api(path, body=None, method=None):
            if path == "/check-runs/71": return deepcopy(self.check)
            if path.startswith("/check-runs/71/annotations?"): return [{"message": "Error: Process completed with exit code 1"}]
            if path == "/actions/runs/90": return deepcopy(self.workflow)
            if path == "/actions/jobs/800": return deepcopy(self.job)
            return original(path, body, method)
        self.f.api = api

    def test_empty_annotations_use_bound_actions_log_windows_and_never_mutate(self):
        secret = "github_pat_private_fixture_12345678901234567890"
        logs = "normal build output\nthread frame_fixture panicked at frame.rs\nassertion failed: expected LF, got CRLF\n" + secret + "\nhttps://signed.example.invalid/path?token=private\n"
        with patch("scripts.merge_github_pr.job_log", return_value=logs) as download:
            result = self.f.publish(defer_pending=True)
        download.assert_called_once_with("owner/repo", 800, 20 * 1024 * 1024)
        self.assertTrue(result["failed"])
        self.assertEqual((result["checks"][0]["id"], result["checks"][0]["job_id"]), (71, 800))
        encoded = json.dumps(result)
        self.assertIn("expected LF", encoded)
        self.assertNotIn(secret, encoded)
        self.assertNotIn("signed.example", encoded)
        self.assertEqual(json.loads((self.f.root / "merge-ci-failed.json").read_text()), result)
        self.assertLessEqual(sum(len(item["text"]) for item in result["diagnostics"]), 12000)
        self.assertFalse(any(body is not None or method == "PUT" for _, body, method in self.f.remote))
        self.assertFalse(any("push" in command for command in self.f.calls))

    def test_running_check_or_current_workflow_rerun_waits_before_old_gate_failure(self):
        self.f.checks.append({"id": 72, "head_sha": self.f.head, "status": "in_progress", "conclusion": None})
        with patch("scripts.merge_github_pr.job_log") as download:
            self.assertTrue(self.f.publish(defer_pending=True)["pending"])
        download.assert_not_called()
        self.assertFalse((self.f.root / "merge-ci-failed.json").exists())
        self.f.checks = [self.check]; self.workflow.update(status="in_progress", conclusion=None, run_attempt=2)
        self.assertTrue(self.f.publish(defer_pending=True)["pending"])
        self.assertFalse((self.f.root / "merge-ci-failed.json").exists())

    def test_job_id_is_from_canonical_url_and_bound_to_check_not_assumed_equal(self):
        self.job["check_run_url"] = "https://api.github.com/repos/owner/repo/check-runs/999"
        with patch("scripts.merge_github_pr.job_log") as download, self.assertRaisesRegex(MergeBlocked, "does not match"):
            self.f.publish(defer_pending=True)
        download.assert_not_called()
        self.assertFalse((self.f.root / "merge-ci-failed.json").exists())

    def test_current_target_can_advance_but_source_or_pr_identity_cannot_change(self):
        self.f.branch_head = "e" * 40
        with patch("scripts.merge_github_pr.job_log", return_value="FAILED fixture\nassertion expected LF\n"):
            result = self.f.publish(defer_pending=True)
        self.assertEqual(result["target_head"], "e" * 40)
        self.f.row["head"]["ref"] = "unrelated"
        with self.assertRaises(MergeBlocked): self.f.publish(defer_pending=True)

    def test_cancelled_check_or_external_status_failure_never_triggers_source_repair(self):
        self.f.checks.append({"id": 72, "head_sha": self.f.head, "status": "completed", "conclusion": "cancelled"})
        with self.assertRaises(MergeBlocked): self.f.publish(defer_pending=True)
        self.assertFalse((self.f.root / "merge-ci-failed.json").exists())

    def test_excerpt_is_bounded_and_strips_headers_urls_and_environment_secrets(self):
        raw = "\n".join("error: assertion failed " + str(index) + " x" * 300 for index in range(200))
        raw += "\nAuthorization: Bearer privatefixtureauthorization\n"
        with patch.dict("os.environ", {"TEST_SECRET": "privatefixtureauthorization"}):
            excerpt = error_windows(raw, 12000)
        self.assertLessEqual(len(excerpt), 12000)
        self.assertNotIn("privatefixtureauthorization", excerpt)

    def test_real_log_subprocess_is_bounded_and_only_fixed_gh_job_endpoint_is_used(self):
        spawn = subprocess.Popen
        commands = []
        def fake(argv, **kwargs):
            commands.append(argv)
            return spawn([sys.executable, "-c", "import sys;sys.stdout.write('x'*4096);sys.stdout.flush()"], **kwargs)
        with patch("scripts.merge_github_pr.subprocess.Popen", side_effect=fake):
            with self.assertRaisesRegex(MergeBlocked, "exceed"):
                job_log("owner/repo", 800, maximum=1024)
        self.assertEqual(commands, [["gh", "api", "--hostname", "github.com", "--method", "GET", "repos/owner/repo/actions/jobs/800/logs"]])


if __name__ == "__main__": unittest.main()
