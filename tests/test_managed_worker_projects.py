import json
from pathlib import Path
import subprocess
import tempfile
from types import SimpleNamespace
import unittest
from unittest.mock import patch

from swarmhub.managed_worker_projects import ManagedProjects


class ManagedWorkerProjectsTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.root = Path(self.temp.name)
        self.state = self.root / "private"
        self.state.mkdir()
        self.worker = SimpleNamespace(id="worker-a", config={"managed_projects": {"enabled": True}},
            projects={"existing": {"root": str(self.root / "personal")}}, state=self.state,
            worktrees=self.root / "development" / "worktrees")
        self.entry = {"id": "repo-demo", "github_repo": "owner/demo", "completion_action": "verify",
            "source_sync": {"remote": "origin", "branches": ["main"], "default_branch": "main"},
            "test_commands": [["python3", "-m", "unittest"]]}
        self.manager = ManagedProjects(self.worker)

    def tearDown(self):
        self.temp.cleanup()

    def test_no_enrollment_without_operator_opt_in(self):
        self.worker.config = {}
        manager = ManagedProjects(self.worker)
        self.worker._request = lambda *_: self.fail("Disabled enrollment must not call the controller")
        manager.sync()
        self.assertIsNone(manager.thread)
        self.assertFalse(manager.enabled)

    def test_manifest_cannot_redirect_local_source_or_enable_publication(self):
        entry = {**self.entry, "root": "/a/personal/checkout", "github_token_file": "/private/key"}
        local = self.manager._local(entry)
        self.assertEqual(Path(local["root"]), self.manager.root / "repo-demo")
        self.assertNotIn("github_token_file", local)
        for changed in ({"auto_deploy": True}, {"completion_action": "merge"}, {"deploy_commands": [["publish"]]},
                        {"source_sync": {"remote": "origin", "branches": ["main"], "default_branch": "other"}}):
            with self.assertRaises(ValueError):
                self.manager._local({**self.entry, **changed})

    def test_controller_publication_needs_matching_private_repository_branch_and_policy(self):
        entry = {**self.entry, 'completion_action': 'merge', 'merge_enabled': True, 'merge_policy': 'pull_request',
                 'merge_commands': [['@adapter:github-merge']], 'merge_branches': ['main'],
                 'command_adapters': {'github-merge': ['untrusted-command']}}
        unavailable = self.manager._local(entry)
        self.assertEqual(unavailable['merge_policy'], 'never')
        self.assertFalse(unavailable.get('merge_enabled', False))
        self.assertEqual(unavailable['merge_commands'], [])
        self.manager.options['publication'] = {'OWNER/Demo': {'branches': ['main'], 'policy': 'pull_request',
                                                             'command': ['/trusted/private-publisher']}}
        enrolled = self.manager._local(entry)
        self.assertTrue(enrolled['merge_enabled'])
        self.assertEqual(enrolled['merge_branches'], ['main'])
        self.assertEqual(enrolled['merge_commands'], [['@adapter:github-merge']])
        self.assertEqual(enrolled['command_adapters'], {'github-merge': ['/trusted/private-publisher']})
        mismatched = self.manager._local({**entry, 'merge_policy': 'protected_pr'})
        self.assertFalse(mismatched.get('merge_enabled', False))
        for changed in ({'merge_commands': [['untrusted-command']]}, {'auto_deploy': True}):
            with self.subTest(changed=changed), self.assertRaises(ValueError): self.manager._local({**entry, **changed})

    def test_refuses_unowned_existing_directory(self):
        target = self.manager._path(self.entry)
        target.mkdir(parents=True)
        (target / "keep").write_text("personal data")
        with self.assertRaisesRegex(ValueError, "managed_source_conflict"):
            self.manager._clone(self.entry)
        self.assertEqual((target / "keep").read_text(), "personal data")

    def test_private_evidence_default_survives_enrollment_and_rejects_custom_paths(self):
        expected = ["*.png", "*.json"]
        self.assertEqual(self.manager._local(self.entry)["evidence_globs"], expected)
        self.manager.managed["repo-demo"] = {**self.entry, "evidence_globs": expected}
        self.manager._publish()
        self.assertEqual(self.worker.projects["repo-demo"]["evidence_globs"], expected)
        for patterns in (["/private/*.png"], ["../*.json"], ["**/*.png"], "*.png", None):
            with self.subTest(patterns=patterns), self.assertRaises(ValueError):
                self.manager._local({**self.entry, "evidence_globs": patterns})

    def test_clone_pins_github_and_does_not_checkout_personal_branch(self):
        calls = []
        def run(argv, **kwargs):
            calls.append((argv, kwargs))
            if argv[1:3] == ["repo", "clone"]:
                destination = Path(argv[4]); (destination / ".git").mkdir(parents=True)
                return subprocess.CompletedProcess(argv, 0, b"", b"")
            return subprocess.CompletedProcess(argv, 0, "https://github.com/owner/demo.git\n", "")
        with patch("swarmhub.managed_worker_projects.shutil.which", return_value="/usr/bin/gh"), patch("swarmhub.managed_worker_projects.subprocess.run", side_effect=run):
            self.manager._clone(self.entry)
        self.assertEqual(calls[0][0][3], "https://github.com/owner/demo")
        self.assertIn("--no-checkout", calls[0][0])
        self.assertEqual(calls[0][1]["env"]["GIT_TERMINAL_PROMPT"], "0")
        self.assertTrue(self.manager._owned(self.entry))
        self.assertEqual(set(self.worker.projects), {"existing"})

    def test_failure_status_does_not_expose_provider_output(self):
        self.worker._request = lambda *_: {"projects": [self.entry]}
        self.worker._advertise = lambda: None
        with patch.object(self.manager, "_clone", side_effect=ValueError("secret credential body")):
            self.manager._sync()
        self.assertEqual(self.manager.observations()["repo-demo"], {"status": "error", "reason": "repository_connection_failed"})
        self.assertNotIn("repo-demo", self.worker.projects)

    def test_revocation_removes_advertisement_without_deleting_owned_source(self):
        target = self.manager._path(self.entry)
        (target / ".git").mkdir(parents=True)
        (target / ".git" / "kordlet-owner.json").write_text(json.dumps({"project": "repo-demo", "github_repo": "owner/demo"}))
        self.manager.managed["repo-demo"] = self.entry
        self.manager.status["repo-demo"] = {"status": "ready", "reason": ""}
        self.manager._publish()
        self.worker._request = lambda *_: {"projects": []}
        self.worker._advertise = lambda: None
        self.manager._sync()
        self.assertEqual(set(self.worker.projects), {"existing"})
        self.assertEqual(self.manager.observations(), {})
        self.assertTrue(target.is_dir())

    def test_failed_existing_enrollment_withdraws_advertisement_without_deleting_source(self):
        target = self.manager._path(self.entry)
        (target / ".git").mkdir(parents=True)
        (target / ".git" / "kordlet-owner.json").write_text(json.dumps({"project": "repo-demo", "github_repo": "owner/demo"}))
        keep = target / "keep.txt"
        keep.write_text("Owned source retained for inspection")
        self.manager.managed["repo-demo"] = self.entry
        self.manager._publish()
        self.assertIn("repo-demo", self.worker.projects)
        self.worker._request = lambda *_: {"projects": [self.entry]}
        self.worker._advertise = lambda: None
        with patch.object(self.manager, "_clone", side_effect=ValueError("managed_source_conflict")):
            self.manager._sync()
        self.assertNotIn("repo-demo", self.manager.managed)
        self.assertNotIn("repo-demo", self.worker.projects)
        self.assertEqual(self.manager.observations()["repo-demo"], {"status": "error", "reason": "managed_source_conflict"})
        self.assertEqual(keep.read_text(), "Owned source retained for inspection")

    def test_symlinked_git_directory_cannot_satisfy_owned_source_marker(self):
        target = self.manager._path(self.entry)
        target.mkdir(parents=True)
        other = self.root / "unrelated-git-metadata"
        other.mkdir()
        marker = other / "kordlet-owner.json"
        marker.write_text(json.dumps({"project": "repo-demo", "github_repo": "owner/demo"}))
        (target / ".git").symlink_to(other, target_is_directory=True)
        self.assertFalse(self.manager._owned(self.entry))
        with self.assertRaisesRegex(ValueError, "managed_source_conflict"), \
             patch("swarmhub.managed_worker_projects.subprocess.run", side_effect=AssertionError("must not invoke Git through symlink")):
            self.manager._clone(self.entry)
        self.assertTrue(marker.is_file())
        self.assertTrue((target / ".git").is_symlink())

    def test_rejects_symlinked_source_root(self):
        other = self.root / "other"; other.mkdir()
        self.manager.root.parent.mkdir(parents=True)
        self.manager.root.symlink_to(other, target_is_directory=True)
        with self.assertRaisesRegex(ValueError, "managed_source_conflict"):
            self.manager._clone(self.entry)


if __name__ == "__main__":
    unittest.main()
