"""Deferred checks retain exact PR identity without inventing merge success."""
from copy import deepcopy
import json
from pathlib import Path
import tempfile
import unittest
from unittest.mock import Mock, patch

from scripts.merge_github_pr import GitHubMerge, MergeBlocked, main
from swarmhub.worker import Worker, WorkerError


class DeferredHelperTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(); self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name)
        self.head, self.base, self.tree, self.merge = (char * 40 for char in "abcd")
        self.env = {"KORDLET_GITHUB_REPO": "owner/repo", "KORDLET_EXPECTED_COMMIT": self.head,
            "KORDLET_BASE_COMMIT": self.base, "KORDLET_TARGET_BRANCH": "release", "KORDLET_RUN_ID": "run-fixture",
            "KORDLET_EVIDENCE_DIR": self.temp.name}
        self.row = {"number": 7, "state": "open", "merged": False, "draft": False, "mergeable": False,
                    "mergeable_state": "blocked", "head": {"sha": self.head}, "base": {"ref": "release"}}
        self.existing = []; self.calls = []; self.remote = []
        self.branch_head = self.base
        self.post_write_error = False
        self.checks = [{"head_sha": self.head, "status": "in_progress", "conclusion": None}]
        self.statuses = []

    def command(self, argv, **kwargs):
        self.calls.append(argv)
        if argv[1:3] == ["check-ref-format", "--branch"]: return b"release\n"
        if argv[1:] == ["rev-parse", "HEAD"]: return self.head.encode()
        if argv[1] == "rev-parse": return self.tree.encode()
        return b""

    def api(self, suffix, body=None, method=None):
        self.remote.append((suffix, body, method))
        if suffix == "/branches/release": return {"name": "release", "protected": False, "commit": {"sha": self.branch_head}}
        if suffix.startswith("/pulls?"): return self.existing
        if suffix == "/pulls": return {"number": 7}
        if suffix == "/pulls/7": return deepcopy(self.row)
        if suffix.startswith("/commits/" + self.head + "/check-runs?"):
            return {"total_count": len(self.checks), "check_runs": deepcopy(self.checks)}
        if suffix.startswith("/commits/" + self.head + "/status?"):
            return {"sha": self.head, "state": "pending" if not self.statuses or any(item["state"] == "pending" for item in self.statuses) else "failure" if any(item["state"] in {"failure", "error"} for item in self.statuses) else "success",
                    "total_count": len(self.statuses), "statuses": deepcopy(self.statuses)}
        if suffix == "/pulls/7/merge":
            if self.post_write_error: raise MergeBlocked("Command outcome is uncertain")
            return {"merged": False}
        if suffix == "/git/commits/" + self.merge: return {"tree": {"sha": self.tree}}
        raise AssertionError(suffix)

    def publish(self, **kwargs):
        with patch("scripts.merge_github_pr.run", side_effect=self.command):
            adapter = GitHubMerge(self.env, require_protection=False)
            with patch.object(adapter, "api", side_effect=self.api):
                return adapter.publish(wait_seconds=0, **kwargs)

    def test_deferred_zero_wait_writes_only_bounded_exact_pending_receipt(self):
        result = self.publish(defer_pending=True)
        expected = {"pending": True, "pr_number": 7, "pr_url": "https://github.com/owner/repo/pull/7",
                    "head": self.head, "target_branch": "release", "phase": "waiting_checks"}
        self.assertEqual(result, expected)
        proof = self.root / "merge-pending.json"
        self.assertEqual(json.loads(proof.read_text()), expected)
        self.assertLess(proof.stat().st_size, 16384)
        self.assertFalse((self.root / "merge-result.json").exists())
        self.assertFalse(any(method == "PUT" for _, _, method in self.remote))

    def test_default_blocking_behavior_does_not_defer_pending(self):
        with self.assertRaisesRegex(MergeBlocked, "pending normal checks"):
            self.publish()
        self.assertFalse((self.root / "merge-pending.json").exists())

    def test_fresh_poll_reuses_existing_pr_and_reconciles_actual_merge_after_target_advanced(self):
        self.publish(defer_pending=True)
        self.existing = [{"number": 7}]
        self.calls.clear(); self.remote.clear()
        self.row.update(state="closed", merged=True, merge_commit_sha=self.merge)
        self.branch_head = self.merge
        result = self.publish(defer_pending=True)
        self.assertTrue(result["merged"])
        self.assertTrue((self.root / "merge-result.json").is_file())
        self.assertFalse((self.root / "merge-pending.json").exists())
        self.assertFalse(any("push" in command for command in self.calls))
        self.assertFalse(any(body is not None or method == "PUT" for _, body, method in self.remote))

    def test_closed_wrong_identity_conflicted_draft_or_unknown_outcome_never_becomes_pending(self):
        original = deepcopy(self.row)
        for changes in ({"state": "closed"}, {"head": {"sha": "e" * 40}}, {"base": {"ref": "main"}},
                        {"mergeable_state": "dirty"}, {"draft": True}, {"merged": None}, {"state": None}):
            self.row = {**deepcopy(original), **changes}
            with self.subTest(changes=changes), self.assertRaises(MergeBlocked): self.publish(defer_pending=True)
            self.assertFalse((self.root / "merge-pending.json").exists())

    def test_destination_change_is_not_deferred(self):
        self.branch_head = "e" * 40
        with self.assertRaisesRegex(MergeBlocked, "Destination changed"): self.publish(defer_pending=True)
        self.assertFalse((self.root / "merge-pending.json").exists())
        self.assertFalse(any("push" in command for command in self.calls))

    def test_uncertain_or_unconfirmed_merge_write_is_never_deferred(self):
        self.existing = [{"number": 7}]
        self.row.update(mergeable=True, mergeable_state="clean")
        self.env["KORDLET_PUBLICATION_PR_NUMBER"] = "7"
        self.row["head"].update(ref="codex/kordlet/run-fixture", repo={"full_name": "owner/repo"})
        self.row["base"]["repo"] = {"full_name": "owner/repo"}
        self.checks = []
        for error in (True, False):
            self.post_write_error = error
            with self.subTest(error=error), self.assertRaises(MergeBlocked): self.publish(defer_pending=True)
            self.assertFalse((self.root / "merge-pending.json").exists())
            self.assertFalse((self.root / "merge-result.json").exists())

    def test_resumed_poll_pins_original_pr_and_never_replaces_a_retargeted_or_missing_pr(self):
        self.env["KORDLET_PUBLICATION_PR_NUMBER"] = "7"
        original = deepcopy(self.row)
        original["head"]["ref"] = "codex/kordlet/run-fixture"
        original["head"]["repo"] = {"full_name": "owner/repo"}
        original["base"]["repo"] = {"full_name": "owner/repo"}
        for change in ({"base": {"ref": "main"}}, {"head": {"sha": self.head, "ref": "other-source"}}, {"state": "closed"}):
            self.row = {**deepcopy(original), **change}; self.remote.clear(); self.calls.clear()
            with self.subTest(change=change), self.assertRaises(MergeBlocked): self.publish(defer_pending=True)
            self.assertEqual(self.remote[0][0], "/pulls/7")
            self.assertFalse(any("push" in command for command in self.calls))
            self.assertFalse(any(body is not None or method == "PUT" or path.startswith("/pulls?") for path, body, method in self.remote))
        with patch("scripts.merge_github_pr.run", side_effect=self.command):
            adapter = GitHubMerge(self.env, require_protection=False)
            with patch.object(adapter, "api", side_effect=MergeBlocked("Recorded PR unavailable")) as remote, self.assertRaises(MergeBlocked):
                adapter.publish(wait_seconds=0, defer_pending=True)
            remote.assert_called_once_with("/pulls/7")

    def test_resumed_pr_requires_actual_number_and_both_repository_identities_before_writes(self):
        self.env["KORDLET_PUBLICATION_PR_NUMBER"] = "7"
        self.row["head"].update(ref="codex/kordlet/run-fixture", repo={"full_name": "owner/repo"})
        self.row["base"]["repo"] = {"full_name": "owner/repo"}
        original = deepcopy(self.row)
        for missing in ("number", "head_repo", "base_repo"):
            self.row = deepcopy(original); self.remote.clear(); self.calls.clear()
            if missing == "number": self.row.pop("number")
            else: self.row[missing.removesuffix("_repo")].pop("repo")
            with self.subTest(missing=missing), self.assertRaises(MergeBlocked): self.publish(defer_pending=True)
            self.assertEqual(self.remote[0][0], "/pulls/7")
            self.assertFalse(any("push" in command for command in self.calls))
            self.assertFalse(any(body is not None or method == "PUT" for _, body, method in self.remote))

    def test_failed_cancelled_or_action_required_checks_are_not_waiting(self):
        self.row["mergeable_state"] = "unstable"
        for conclusion in ("failure", "cancelled", "action_required", "timed_out", "stale"):
            self.checks = [{"head_sha": self.head, "status": "completed", "conclusion": conclusion}]
            with self.subTest(conclusion=conclusion), self.assertRaisesRegex(MergeBlocked, "failed or was cancelled"):
                self.publish(defer_pending=True)
            self.assertFalse((self.root / "merge-pending.json").exists())
        self.checks = []
        for state in ("error", "failure"):
            self.statuses = [{"state": state}]
            with self.subTest(state=state), self.assertRaisesRegex(MergeBlocked, "status check failed"):
                self.publish(defer_pending=True)

    def test_active_optional_checks_wait_even_when_pr_is_mergeable_and_empty_status_pending_is_not_proof(self):
        self.row.update(mergeable=True, mergeable_state="clean")
        self.assertTrue(self.publish(defer_pending=True)["pending"])
        self.assertFalse(any(method == "PUT" for _, _, method in self.remote))
        (self.root / "merge-pending.json").unlink()
        self.env["KORDLET_PUBLICATION_PR_NUMBER"] = "7"
        self.row["head"].update(ref="codex/kordlet/run-fixture", repo={"full_name": "owner/repo"})
        self.row["base"]["repo"] = {"full_name": "owner/repo"}
        self.row["mergeable_state"] = "blocked"; self.checks = []
        with self.assertRaises(MergeBlocked): self.publish(defer_pending=True)
        self.assertFalse((self.root / "merge-pending.json").exists())
        self.row["requested_reviewers"] = [{"login": "reviewer"}]
        self.assertTrue(self.publish(defer_pending=True)["pending"])

    def test_first_deferred_clean_pr_without_registered_checks_waits_then_anchored_poll_can_merge(self):
        self.row.update(mergeable=True, mergeable_state="clean")
        self.checks = []
        first = self.publish(defer_pending=True)
        self.assertTrue(first["pending"])
        self.assertFalse(any(method == "PUT" for _, _, method in self.remote))
        self.assertFalse((self.root / "merge-result.json").exists())
        self.env["KORDLET_PUBLICATION_PR_NUMBER"] = str(first["pr_number"])
        self.row["head"].update(ref="codex/kordlet/run-fixture", repo={"full_name": "owner/repo"})
        self.row["base"]["repo"] = {"full_name": "owner/repo"}
        self.remote.clear(); self.calls.clear()
        original = self.api
        def api(suffix, body=None, method=None):
            value = original(suffix, body, method)
            if method == "PUT":
                self.row.update(merged=True, state="closed", merge_commit_sha=self.merge)
            return value
        with patch.object(self, "api", side_effect=api): second = self.publish(defer_pending=True)
        self.assertTrue(second["merged"])
        self.assertEqual(self.remote[0][0], "/pulls/7")
        self.assertEqual(sum(method == "PUT" for _, _, method in self.remote), 1)
        self.assertFalse(any("push" in command for command in self.calls))
        self.assertFalse(any(path == "/pulls" for path, _, _ in self.remote))

    def test_check_pagination_is_bounded_and_second_page_failure_is_visible(self):
        original = self.api
        def api(suffix, body=None, method=None):
            if "/check-runs?" in suffix:
                if suffix.endswith("page=1"):
                    return {"total_count": 101, "check_runs": [{"head_sha": self.head, "status": "completed", "conclusion": "success"}] * 100}
                return {"total_count": 101, "check_runs": [{"head_sha": self.head, "status": "completed", "conclusion": "failure"}]}
            return original(suffix, body, method)
        with patch.object(self, "api", side_effect=api), self.assertRaisesRegex(MergeBlocked, "failed"):
            self.publish(defer_pending=True)
        self.checks = [{"head_sha": self.head, "status": "in_progress", "conclusion": None}] * 501
        with self.assertRaisesRegex(MergeBlocked, "bounded poll"): self.publish(defer_pending=True)

    def test_cli_defer_flag_is_opt_in_and_forwarded_without_changing_wait(self):
        with patch("sys.argv", ["merge_github_pr.py", "--defer-pending", "--wait-seconds", "0"]), patch("scripts.merge_github_pr.GitHubMerge") as adapter, patch("builtins.print"):
            adapter.return_value.publish.return_value = {"pending": True}
            self.assertEqual(main(), 0)
            adapter.return_value.publish.assert_called_once_with(dry_run=False, wait_seconds=0, defer_pending=True)


class PendingWorkerTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(); self.addCleanup(self.temp.cleanup)
        self.root = Path(self.temp.name); self.head = "a" * 40
        self.worker = Worker.__new__(Worker); self.worker._secrets = []
        self.worker._git = Mock(side_effect=self.git)
        self.worker._evidence_dir = Mock(return_value=self.root)
        self.worker._command_environment = Mock(return_value={})
        self.local = {"merge_commands": [["enrolled-helper"]], "merge_enabled": True, "merge_policy": "pull_request",
                      "merge_branches": ["release"], "github_repo": "owner/repo"}
        self.job = {"stage": "merge", "target_branch": "release", "workspace": {"expected_commit": self.head},
                    "project_config": deepcopy(self.local), "limits": {"timeout_s": 30}}
        self.pending = {"pending": True, "pr_number": 7, "pr_url": "https://github.com/owner/repo/pull/7",
                        "head": self.head, "target_branch": "release", "phase": "waiting_checks"}
        self.row = {"merged": False, "state": "open", "head": {"sha": self.head}, "base": {"ref": "release"}}
        self.write(self.pending)
        self.process = patch("swarmhub.worker.run_process", return_value={"returncode": 0, "error": None, "duration_s": .1}).start()
        self.remote = patch("swarmhub.worker.GitHubAPI").start()
        self.remote.return_value._read.return_value = self.row
        self.addCleanup(patch.stopall)

    def git(self, cwd, *args, **kwargs):
        return SimpleResult(self.head if args == ("rev-parse", "HEAD") else "")

    def write(self, value):
        (self.root / "merge-pending.json").write_text(json.dumps(value))

    def execute(self):
        return self.worker._command_stage(self.job, self.root, self.local, lambda: False, lambda *_: None)

    def test_exact_pending_is_independently_read_and_returns_non_success_with_zero_command_receipt(self):
        result = self.execute()
        self.assertFalse(result["ok"])
        self.assertEqual(result["error"], "publication_pending")
        self.assertEqual(result["data"]["publication_pending"], self.pending)
        self.assertEqual(result["data"]["failure"], {"category": "publication", "reason": "checks_pending"})
        self.assertEqual(result["data"]["commands"][0]["returncode"], 0)
        self.assertNotIn("merge", result["data"])
        self.remote.return_value._read.assert_called_once_with("/pulls/7")
        self.remote.return_value.merged_pull_request.assert_not_called()

    def test_malformed_or_wrong_scope_pending_is_rejected_before_remote_read(self):
        for change in ({"head": "b" * 40}, {"target_branch": "main"}, {"pr_number": True}, {"pending": False},
                       {"pr_url": "https://other.example/pull/7"}, {"phase": "merged"}, {"private_text": "must not leak"}):
            self.write({**self.pending, **change})
            with self.subTest(change=change), self.assertRaises(WorkerError) as failure: self.execute()
            self.assertEqual(failure.exception.category, "integrity")
        self.remote.return_value._read.assert_not_called()

    def test_actual_closed_merged_or_wrong_remote_identity_never_returns_pending(self):
        for change in ({"state": "closed"}, {"merged": True}, {"head": {"sha": "b" * 40}}, {"base": {"ref": "main"}}):
            self.remote.return_value._read.return_value = {**self.row, **change}
            with self.subTest(change=change), self.assertRaises(WorkerError): self.execute()

    def test_changed_head_or_tracked_source_rejects_pending_before_remote_read(self):
        for head, dirty in (("b" * 40, ""), (self.head, " M source.py")):
            def git(cwd, *args, **kwargs):
                return SimpleResult(head if args == ("rev-parse", "HEAD") else dirty if args[:1] == ("status",) else "")
            self.worker._git.side_effect = git
            with self.subTest(head=head, dirty=dirty), self.assertRaises(WorkerError) as failure: self.execute()
            self.assertEqual(failure.exception.category, "integrity")
        self.remote.return_value._read.assert_not_called()

    def test_nonzero_command_or_process_error_never_adopts_old_pending_receipt(self):
        for outcome in ({"returncode": 1, "error": None}, {"returncode": 0, "error": "timeout"}):
            self.process.return_value = {**outcome, "duration_s": .1}
            result = self.execute()
            self.assertFalse(result["ok"]); self.assertNotIn("publication_pending", result["data"])
        self.remote.return_value._read.assert_not_called()

    def test_oversized_pending_receipt_is_refused(self):
        (self.root / "merge-pending.json").write_text("x" * 16385)
        with self.assertRaises(WorkerError): self.execute()
        self.remote.return_value._read.assert_not_called()

    def test_resumed_poll_uses_only_immutable_claimed_pr_and_rejects_changed_receipt(self):
        self.job["publication_pending"] = deepcopy(self.pending)
        self.worker._command_environment.return_value = {"KORDLET_PUBLICATION_PR_NUMBER": "999"}
        self.assertEqual(self.execute()["error"], "publication_pending")
        self.assertEqual(self.process.call_args.kwargs["env"]["KORDLET_PUBLICATION_PR_NUMBER"], "7")
        self.write({**self.pending, "pr_number": 8, "pr_url": "https://github.com/owner/repo/pull/8"})
        self.remote.return_value._read.reset_mock()
        with self.assertRaises(WorkerError): self.execute()
        self.remote.return_value._read.assert_not_called()

    def test_operator_reconciliation_anchor_uses_exact_pr_without_accepting_reconciling_output(self):
        self.job["publication_pending"] = {**self.pending, "phase": "reconciling"}
        self.assertEqual(self.execute()["error"], "publication_pending")
        self.assertEqual(self.process.call_args.kwargs["env"]["KORDLET_PUBLICATION_PR_NUMBER"], "7")
        self.write({**self.pending, "phase": "reconciling"})
        with self.assertRaises(WorkerError): self.execute()

    def test_wrong_anchor_stops_before_command_and_ambient_pr_is_never_authority(self):
        self.job["publication_pending"] = {**self.pending, "target_branch": "main"}
        with self.assertRaises(WorkerError): self.execute()
        self.process.assert_not_called()
        self.job.pop("publication_pending")
        self.worker._command_environment.return_value = {"KORDLET_PUBLICATION_PR_NUMBER": "999"}
        self.execute()
        self.assertNotIn("KORDLET_PUBLICATION_PR_NUMBER", self.process.call_args.kwargs["env"])


class SimpleResult:
    def __init__(self, stdout): self.stdout = stdout; self.returncode = 0


if __name__ == "__main__": unittest.main()
