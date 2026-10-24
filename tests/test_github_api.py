import io
import json
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch
import urllib.error

from swarmhub.github_api import GitHubAPI, GitHubUnavailable, branch_name


class GitHubAPITests(unittest.TestCase):
    def test_branch_names_are_git_refs_not_commands_or_paths(self):
        self.assertEqual(branch_name("releases/v2.0"), "releases/v2.0")
        for value in ("--force", "../main", "main.lock", "a//b", "a@{b", "a b", "a\\b", "a\ncommand"):
            with self.subTest(value=value), self.assertRaises(ValueError):
                branch_name(value)

    def test_direct_api_uses_private_token_and_fixed_https_host(self):
        with tempfile.TemporaryDirectory() as directory:
            key = Path(directory) / "github.key"; key.write_text("fixture-private-key-123456789"); key.chmod(0o600)
            client = GitHubAPI({"github_repo": "owner/repo", "github_token_file": str(key)})
            responses = [io.BytesIO(json.dumps([{"name": "main", "protected": True}]).encode()), io.BytesIO(b'{"default_branch":"main"}')]
            with patch.object(client.opener, "open", side_effect=responses) as opener:
                result = client.branches()
            self.assertTrue(result["available"])
            self.assertEqual(result["default_branch"], "main")
            self.assertEqual(result["branches"], [{"name": "main", "protected": True}])
            self.assertTrue(all(call.args[0].full_url.startswith("https://api.github.com/repos/owner/repo") for call in opener.call_args_list))
            self.assertNotIn("fixture-private-key", json.dumps(result))

    def test_cli_fallback_is_read_only_argv_without_token_export(self):
        client = GitHubAPI({"github_repo": "owner/repo"})
        import subprocess
        outputs = [subprocess.CompletedProcess([], 0, b'[{"name":"preview","protected":false}]'), subprocess.CompletedProcess([], 0, b'{"default_branch":"preview"}')]
        with patch("swarmhub.github_api.subprocess.run", side_effect=outputs) as run:
            result = client.branches()
        self.assertEqual(result["default_branch"], "preview")
        self.assertEqual(run.call_args_list[0].args[0], ["gh", "api", "--hostname", "github.com", "repos/owner/repo/branches?per_page=100&page=1"])
        self.assertNotIn("shell", run.call_args.kwargs)
        self.assertNotIn("env", run.call_args.kwargs)

    def test_missing_access_never_fabricates_main(self):
        self.assertFalse(GitHubAPI({}).branches()["available"])
        client = GitHubAPI({"github_repo": "owner/repo"})
        with patch.object(client, "_read", side_effect=GitHubUnavailable("private error")):
            result = client.branches()
        self.assertEqual(result["branches"], [])
        self.assertNotIn("private error", json.dumps(result))

    def test_merge_evidence_requires_real_merged_target_and_exact_head(self):
        client = GitHubAPI({"github_repo": "owner/repo"})
        head = "a" * 40
        row = {"merged": True, "base": {"ref": "main"}, "head": {"sha": head}}
        with patch.object(client, "_read", return_value=row):
            self.assertTrue(client.merged_pull_request(3, "main", head)["merged"])
        for changed in ({**row, "merged": False}, {**row, "base": {"ref": "other"}}, {**row, "head": {"sha": "b" * 40}}):
            with patch.object(client, "_read", return_value=changed), self.assertRaises(GitHubUnavailable):
                client.merged_pull_request(3, "main", head)


if __name__ == "__main__":
    unittest.main()
