import io
import json
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch
import urllib.error

from swarmhub.github_api import GitHubAPI, GitHubNotFound, GitHubUnavailable, branch_name
from swarmhub.project_metadata import collect


class GitHubAPITests(unittest.TestCase):
    def test_worker_metadata_uses_fixed_github_host_and_real_default(self):
        import subprocess
        outputs = [subprocess.CompletedProcess([], 0, b'{"default_branch":"preview"}'),
                   subprocess.CompletedProcess([], 0, b'[{"name":"preview","protected":false}]')]
        with patch("swarmhub.project_metadata.shutil.which", return_value="/local/gh"), patch("swarmhub.project_metadata.subprocess.run", side_effect=outputs) as run:
            result = collect({"demo": {"github_repo": "owner/repo", "github_metadata": True}})
        self.assertEqual(result["demo"]["default_branch"], "preview")
        self.assertEqual(result["demo"]["branches"], [{"name": "preview", "protected": False}])
        self.assertEqual(run.call_args_list[0].args[0], ["/local/gh", "api", "--hostname", "github.com", "repos/owner/repo"])
        self.assertNotIn("shell", run.call_args.kwargs)

    def test_worker_metadata_never_fabricates_protection_or_branch_refs(self):
        import subprocess
        for invalid in ([{"name": "main", "protected": None}], [{"name": "../main", "protected": False}],
                        [{"name": "main", "protected": "false"}]):
            outputs = [subprocess.CompletedProcess([], 0, b'{"default_branch":"main"}'),
                       subprocess.CompletedProcess([], 0, json.dumps(invalid).encode())]
            with patch("swarmhub.project_metadata.shutil.which", return_value="/local/gh"), patch("swarmhub.project_metadata.subprocess.run", side_effect=outputs):
                self.assertEqual(collect({"demo": {"github_repo": "owner/repo", "github_metadata": True}}), {})

    def test_bad_worker_project_does_not_abort_other_enrolled_metadata(self):
        import subprocess
        outputs = [subprocess.CompletedProcess([], 0, b'{"default_branch":"main"}'),
                   subprocess.CompletedProcess([], 0, b'[{"name":"main","protected":true}]')]
        projects = {"bad": {"github_repo": "owner/repo", "github_metadata": True, "github_cli": []},
                    "path": {"github_repo": "owner/..", "github_metadata": True},
                    "demo": {"github_repo": "owner/repo", "github_metadata": True}}
        with patch("swarmhub.project_metadata.shutil.which", return_value="/local/gh"), patch("swarmhub.project_metadata.subprocess.run", side_effect=outputs) as run:
            result = collect(projects)
        self.assertEqual(set(result), {"demo"})
        self.assertEqual(run.call_count, 2)

    def test_worker_api_failure_returns_no_private_stderr_or_synthetic_branch(self):
        import subprocess
        output = subprocess.CompletedProcess([], 1, b'', b'private credential material NEVER_PUBLISH')
        with patch("swarmhub.project_metadata.shutil.which", return_value="/local/gh"), patch("swarmhub.project_metadata.subprocess.run", return_value=output):
            result = collect({"demo": {"github_repo": "owner/repo", "github_metadata": True}})
        self.assertEqual(result, {})
        self.assertNotIn("NEVER_PUBLISH", json.dumps(result))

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

    def test_a_commit_github_never_saw_reads_as_not_found_not_as_lost_access(self):
        client = GitHubAPI({"github_repo": "owner/repo"})
        import subprocess
        missing = subprocess.CompletedProcess([], 1, b'{"message":"Not Found","status":"404"}')
        with patch("swarmhub.github_api.subprocess.run", return_value=missing):
            with self.assertRaises(GitHubNotFound): client._read("/compare/" + "a" * 40 + "...release")
        with patch("swarmhub.github_api.subprocess.run", return_value=subprocess.CompletedProcess([], 1, b'{"message":"Bad credentials","status":"401"}')):
            with self.assertRaises(GitHubUnavailable) as caught: client._read("/branches/release")
        self.assertNotIsInstance(caught.exception, GitHubNotFound)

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
