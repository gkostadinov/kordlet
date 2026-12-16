import json
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

from scripts.merge_github_pr import GitHubMerge, MergeBlocked


class MergeHelperTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory(); self.addCleanup(self.temp.cleanup)
        self.head, self.base, self.tree, self.merge = (char * 40 for char in "abcd")
        self.env = {"KORDLET_GITHUB_REPO": "owner/repo", "KORDLET_EXPECTED_COMMIT": self.head, "KORDLET_BASE_COMMIT": self.base,
                    "KORDLET_TARGET_BRANCH": "main", "KORDLET_RUN_ID": "run-fixture", "KORDLET_EVIDENCE_DIR": self.temp.name}
        self.branch = {"protected": True, "commit": {"sha": self.base}}
        self.protection = {"required_status_checks": {"strict": True, "contexts": ["test"]}, "enforce_admins": {"enabled": True}}
        self.calls = []

    def command(self, argv, **kwargs):
        self.calls.append(argv)
        if argv[1:3] == ["check-ref-format", "--branch"]:
            return b"main\n"
        if argv[1:] == ["rev-parse", "HEAD"]:
            return self.head.encode()
        if argv[1] == "rev-parse":
            return self.tree.encode()
        return b""

    def adapter(self):
        return GitHubMerge(self.env)

    def api(self, suffix, body=None, method=None):
        if suffix == "/branches/main": return self.branch
        if suffix == "/branches/main/protection": return self.protection
        if suffix.startswith("/pulls?"): return []
        if suffix == "/pulls": return {"number": 12}
        if suffix == "/pulls/12/merge": return {"merged": True}
        if suffix == "/pulls/12": return self.pr
        if suffix == "/git/commits/" + self.merge: return {"tree": {"sha": self.tree}}
        raise AssertionError(suffix)

    def direct(self, target="releases/v1.7.0"):
        self.env.update(KORDLET_TARGET_BRANCH=target, KORDLET_MERGE_METHOD="direct", KORDLET_DEFAULT_BRANCH="main")
        pushed = []
        def command(argv, **kwargs):
            if argv[1:3] == ["check-ref-format", "--branch"]:
                return (target + "\n").encode()
            if "push" in argv:
                pushed.append(argv); self.branch["commit"] = {"sha": self.head}
            return self.command(argv, **kwargs)
        def api(suffix, body=None, method=None):
            if suffix == "/branches/" + target.replace("/", "%2F"): return self.branch
            raise AssertionError("direct publication touches no pull request: " + suffix)
        return command, api, pushed

    def test_a_pull_request_only_publication_opens_the_named_branch_and_merges_nothing(self):
        # EMPTY-TARGET-PR-01 and PR-BRANCH-NAME-01: a task without a target branch gets a pull request from its own
        # readable branch; nothing is merged and the destination's protection is not required.
        self.env.update(KORDLET_PUBLISH_MODE="pull_request_only", KORDLET_SOURCE_BRANCH="kordlet/fix-the-parser")
        self.branch = {"protected": False, "commit": {"sha": self.base}}
        self.pr = {"number": 12, "state": "open", "merged": False, "head": {"sha": self.head, "ref": "kordlet/fix-the-parser"},
                   "base": {"ref": "main"}}
        created = []
        def api(suffix, body=None, method=None):
            if suffix == "/pulls":
                created.append(body)
            if suffix.endswith("/merge") or suffix.endswith("/protection"):
                raise AssertionError("a pull-request-only publication never merges or reads protection: " + suffix)
            return self.api(suffix, body, method)
        with patch("scripts.merge_github_pr.run", side_effect=self.command):
            adapter = self.adapter()
            with patch.object(adapter, "api", side_effect=api):
                receipt = adapter.publish()
        self.assertEqual(receipt, {"pull_request_opened": True, "merged": False, "method": "pull_request_only", "target_branch": "main",
                                   "head": self.head, "source_branch": "kordlet/fix-the-parser", "pr_number": 12,
                                   "pr_url": "https://github.com/owner/repo/pull/12"})
        self.assertEqual(created[0]["head"], "kordlet/fix-the-parser")
        self.assertIn("merged nothing", created[0]["body"])
        pushes = [argv for argv in self.calls if "push" in argv]
        self.assertEqual(pushes[0][-1], self.head + ":refs/heads/kordlet/fix-the-parser")
        self.assertFalse(any(arg.startswith("--force") and not arg.startswith("--force-with-lease") for arg in pushes[0]))
        self.assertEqual(json.loads((Path(self.temp.name) / "merge-result.json").read_text()), receipt)
        # A pull request that is no longer open is not reported as opened.
        self.pr["state"] = "closed"
        with patch("scripts.merge_github_pr.run", side_effect=self.command):
            adapter = self.adapter()
            with patch.object(adapter, "api", side_effect=lambda suffix, body=None, method=None:
                              [self.pr] if suffix.startswith("/pulls?") else api(suffix, body, method)), \
                    self.assertRaisesRegex(MergeBlocked, "not open"):
                adapter.publish()

    def test_the_source_branch_is_the_named_one_or_the_run_branch(self):
        with patch("scripts.merge_github_pr.run", side_effect=self.command):
            self.assertEqual(self.adapter().source, "codex/kordlet/run-fixture")
            self.assertFalse(self.adapter().pull_request_only)
            for name in ("kordlet/add-csv-export-2", "codex/kordlet/run-fixture"):
                self.env["KORDLET_SOURCE_BRANCH"] = name
                self.assertEqual(self.adapter().source, name)
            for bad in ("kordlet/Fix", "kordlet/a--b", "kordlet/a/b", "codex/kordlet/other", "main", "kordlet/" + "a" * 57):
                self.env["KORDLET_SOURCE_BRANCH"] = bad
                with self.assertRaisesRegex(MergeBlocked, "source branch"):
                    self.adapter()
            self.env.pop("KORDLET_SOURCE_BRANCH")
            self.env["KORDLET_PUBLISH_MODE"] = "merge_now"
            with self.assertRaisesRegex(MergeBlocked, "Unknown publication mode"):
                self.adapter()
            self.env.update(KORDLET_PUBLISH_MODE="pull_request_only", KORDLET_TARGET_BRANCH="main",
                            KORDLET_MERGE_METHOD="direct", KORDLET_DEFAULT_BRANCH="trunk")
            with self.assertRaises(MergeBlocked):
                self.adapter()

    def test_a_non_default_branch_takes_the_tested_head_directly_without_a_pull_request(self):
        # Owner rule (2026-10-29): only main merges through a PR; release branches take the verified result directly.
        command, api, pushed = self.direct()
        with patch("scripts.merge_github_pr.run", side_effect=command):
            adapter = self.adapter()
            with patch.object(adapter, "api", side_effect=api):
                receipt = adapter.publish()
        self.assertEqual(receipt, {"merged": True, "target_branch": "releases/v1.7.0", "head": self.head, "method": "direct_push",
                                   "merge_commit": self.head, "tree": self.tree})
        self.assertEqual(pushed[0][-1], self.head + ":refs/heads/releases/v1.7.0")
        self.assertFalse(any(arg.startswith("--force") for arg in pushed[0]))
        self.assertIn(["git", "merge-base", "--is-ancestor", self.base, self.head], self.calls)

    def test_direct_publication_never_applies_to_main_or_a_moved_destination(self):
        command, api, pushed = self.direct("main")
        with patch("scripts.merge_github_pr.run", side_effect=command), self.assertRaises(MergeBlocked):
            self.adapter()
        command, api, pushed = self.direct()
        self.branch["commit"] = {"sha": "e" * 40}
        with patch("scripts.merge_github_pr.run", side_effect=command):
            adapter = self.adapter()
            with patch.object(adapter, "api", side_effect=api), self.assertRaises(MergeBlocked):
                adapter.publish()
        self.assertEqual(pushed, [])
        receipt = json.loads((Path(self.temp.name) / "merge-destination-moved.json").read_text())
        self.assertEqual((receipt["target_head"], receipt["tested_base"]), ("e" * 40, self.base))

    def test_dry_run_checks_exact_head_base_and_protection_without_mutation(self):
        with patch("scripts.merge_github_pr.run", side_effect=self.command):
            adapter = self.adapter()
            with patch.object(adapter, "api", side_effect=self.api) as api:
                self.assertTrue(adapter.publish(dry_run=True)["dry_run"])
                self.assertTrue(all(call.args[1:] == () for call in api.call_args_list))
        self.assertFalse(any("push" in args for args in self.calls))
        self.assertEqual(list(Path(self.temp.name).iterdir()), [])

    def test_moved_target_or_weak_protection_stops_before_push(self):
        for changes in ({"commit": {"sha": "e" * 40}}, {"protected": False}):
            with self.subTest(changes=changes), patch("scripts.merge_github_pr.run", side_effect=self.command):
                adapter = self.adapter(); self.branch.update(changes)
                with patch.object(adapter, "api", side_effect=self.api), self.assertRaises(MergeBlocked):
                    adapter.publish()
        self.assertFalse(any("push" in args for args in self.calls))

    def test_a_destination_that_moved_before_any_push_is_recorded_for_integration(self):
        self.branch["commit"] = {"sha": "e" * 40}
        with patch("scripts.merge_github_pr.run", side_effect=self.command):
            adapter = self.adapter()
            with patch.object(adapter, "api", side_effect=self.api), self.assertRaises(MergeBlocked):
                adapter.publish()
        self.assertFalse(any("push" in args for args in self.calls))
        receipt = json.loads((Path(self.temp.name) / "merge-destination-moved.json").read_text())
        self.assertEqual(receipt, {"target_branch": "main", "target_head": "e" * 40, "tested_base": self.base,
                                   "head": self.head, "source_branch": "codex/kordlet/run-fixture"})

    def test_success_requires_actual_merge_and_same_source_tree(self):
        self.pr = {"number": 12, "merged": True, "head": {"sha": self.head}, "base": {"ref": "main"}, "merge_commit_sha": self.merge}
        with patch("scripts.merge_github_pr.run", side_effect=self.command):
            adapter = self.adapter()
            with patch.object(adapter, "api", side_effect=self.api):
                receipt = adapter.publish(wait_seconds=0)
        self.assertTrue(receipt["merged"])
        self.assertTrue((Path(self.temp.name) / "merge-result.json").is_file())
        push = next(args for args in self.calls if "push" in args)
        self.assertIn("--force-with-lease=refs/heads/codex/kordlet/run-fixture:", push)
        self.assertNotIn("--force", push)

    def test_pending_or_edited_pr_never_writes_success_receipt(self):
        for changes in ({"merged": False, "mergeable": None}, {"head": {"sha": "e" * 40}}):
            with self.subTest(changes=changes), patch("scripts.merge_github_pr.run", side_effect=self.command):
                self.pr = {"number": 12, "head": {"sha": self.head}, "base": {"ref": "main"}, **changes}
                adapter = self.adapter()
                with patch.object(adapter, "api", side_effect=self.api), self.assertRaises(MergeBlocked):
                    adapter.publish(wait_seconds=0)
                self.assertFalse((Path(self.temp.name) / "merge-result.json").exists())

    def test_normal_repository_policy_allows_unprotected_target_without_changing_rules(self):
        self.branch["protected"] = False
        self.pr = {"number": 12, "merged": True, "head": {"sha": self.head}, "base": {"ref": "main"}, "merge_commit_sha": self.merge}
        with patch("scripts.merge_github_pr.run", side_effect=self.command):
            adapter = GitHubMerge(self.env, require_protection=False)
            with patch.object(adapter, "api", side_effect=self.api) as api:
                self.assertTrue(adapter.publish(wait_seconds=0)["merged"])
                self.assertFalse(any('/protection' in call.args[0] for call in api.call_args_list))
        self.assertFalse(any('--admin' in argv or '--force' in argv for argv in self.calls))

    def test_final_merge_response_cannot_change_source_or_destination(self):
        self.pr = {"number": 12, "merged": False, "mergeable": True, "mergeable_state": "clean",
                   "head": {"sha": self.head}, "base": {"ref": "main"}}
        reads = 0
        def api(suffix, body=None, method=None):
            nonlocal reads
            if suffix == '/pulls/12':
                reads += 1
                if reads > 1:
                    return {**self.pr, 'merged': True, 'merge_commit_sha': self.merge, 'base': {'ref': 'other'}}
            return self.api(suffix, body, method)
        with patch("scripts.merge_github_pr.run", side_effect=self.command):
            adapter = self.adapter()
            with patch.object(adapter, 'api', side_effect=api), self.assertRaises(MergeBlocked):
                adapter.publish(wait_seconds=0)
        self.assertFalse((Path(self.temp.name) / 'merge-result.json').exists())


if __name__ == "__main__":
    unittest.main()
