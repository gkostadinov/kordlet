"""Owner project setup, real metadata, durable policy and worker isolation."""
import base64
from copy import deepcopy
import json
from pathlib import Path
import subprocess
import tempfile
import time
import unittest
from unittest.mock import patch

from swarmhub.controller import Conflict, Controller
from swarmhub import projects


META = {"github_repo": "owner/repo", "name": "repo", "default_branch": "main", "available": True,
        "branches": [{"name": "main", "protected": True}, {"name": "preview", "protected": False}]}


class ProjectTests(unittest.TestCase):
    def setUp(self):
        self.temp = tempfile.TemporaryDirectory()
        self.addCleanup(self.temp.cleanup)
        self.config = {"data_dir": str(Path(self.temp.name) / "data"), "projects": {"fixture": {"authorization": "Fixture"}},
                       "worker_tokens": {"one": "/private/one.key", "two": "/private/two.key"},
                       "worker_projects": {"one": ["fixture"], "two": ["fixture"]}}
        self.c = Controller(deepcopy(self.config))
        self.addCleanup(self.c.store.close)
        with self.c.lock, self.c.store.transaction():
            self.c.store.put("workers", {"id": "one", "machine": "test", "projects": ["fixture"],
                "harnesses": ["codex"], "last_seen": time.time()})
        self.metadata = patch("swarmhub.projects.preview", return_value=deepcopy(META))
        self.preview = self.metadata.start()
        self.addCleanup(self.metadata.stop)

    def create(self, **fields):
        return projects.create(self.c, {"github_repo": "owner/repo", "idempotency_key": "create-1", **fields})

    def test_repo_normalization_rejects_credentials_or_arbitrary_hosts(self):
        self.assertEqual(projects.normalize_repo("https://github.com/owner/repo.git/"), "owner/repo")
        for value in ("git@github.com:owner/repo", "github.com/owner/repo", "owner/repo.git"):
            self.assertEqual(projects.normalize_repo(value), "owner/repo")
        for value in ("git@other.example:owner/repo", "https://bad.example/owner/repo", "https://user@github.com/owner/repo",
                      "https://github.com/owner/repo?token=private", "owner/..", "--owner/repo", "owner/repo\n"):
            with self.subTest(value=value), self.assertRaises(ValueError):
                projects.normalize_repo(value)

    def test_create_is_verify_only_and_requires_real_checks(self):
        response = self.create()
        public = response["project"]
        self.assertTrue(response["created"])
        self.assertEqual(public["selected_workers"], ["one"])
        self.assertEqual(public["test_command"], "")
        self.assertEqual(public["readiness"]["status"], "needs_checks")
        definition = self.c.project(public["id"])
        self.assertEqual(definition["completion_action"], "verify")
        self.assertEqual(definition["merge_policy"], "never")
        self.assertFalse(definition["auto_deploy"])
        self.assertEqual(definition["test_commands"], [])
        self.assertIn(public["id"], self.c.config["worker_projects"]["one"])
        self.assertNotIn(public["id"], self.c.config["worker_projects"]["two"])
        self.assertNotIn("private", json.dumps(public))

    def test_create_idempotency_survives_restart_and_network_unavailability(self):
        first = self.create(test_command="python3 -m unittest discover -s tests -v")
        restarted = Controller(deepcopy(self.config), store=self.c.store)
        projects.initialize(restarted)
        with patch("swarmhub.projects.preview", side_effect=AssertionError("No second GitHub read")):
            replay = projects.create(restarted, {"github_repo": "owner/repo", "idempotency_key": "create-1",
                                      "test_command": "python3 -m unittest discover -s tests -v"})
        self.assertEqual(first["project"]["id"], replay["project"]["id"])
        self.assertFalse(replay["created"])
        self.assertEqual(restarted.project(first["project"]["id"])["test_commands"][0][0], "@python")
        with self.assertRaises(Conflict):
            self.create(name="Changed")

    def test_client_cannot_enroll_source_paths_credentials_or_publication(self):
        for key, value in (("root", "/private/source"), ("github_token_file", "/private/key"),
                           ("auto_deploy", True), ("merge_enabled", True), ("completion_action", "deploy")):
            with self.subTest(key=key), self.assertRaises(ValueError):
                self.create(**{key: value})
        self.assertEqual(self.preview.call_count, 0)

    def test_malformed_worker_or_harness_values_are_validation_errors(self):
        for fields in ({"worker_ids": [{}]}, {"worker_ids": ["unregistered"]}, {"planner_harness": []}):
            with self.subTest(fields=fields), self.assertRaises(ValueError):
                self.create(**fields)
        self.assertEqual(self.c.store.setting("managed_projects", {}), {})

    def test_missing_workers_and_quoted_command_do_not_fake_readiness(self):
        response = self.create(worker_ids=[], test_command='npm test -- "with spaces"')
        self.assertEqual(response["project"]["readiness"]["status"], "needs_workers")
        self.assertEqual(self.c.project(response["project"]["id"])["test_commands"], [["npm", "test", "--", "with spaces"]])

    def test_source_allowlist_is_bounded_with_actual_default_first(self):
        self.preview.return_value["branches"] = [{"name": "branch" + str(i), "protected": False} for i in range(150)] + META["branches"]
        response = self.create()
        source = self.c.project(response["project"]["id"])["source_sync"]
        self.assertEqual(source["branches"][0], "main")
        self.assertEqual(len(source["branches"]), 100)

    def test_selected_worker_manifest_is_bounded_and_no_server_credentials(self):
        self.c.config["project_management"] = {"github_cli": "/operator/private/gh"}
        card = self.create(worker_ids=["two"], test_command='npm test -- "with space"')["project"]
        self.assertEqual(projects.manifests(self.c, "one")["projects"], [])
        manifest = projects.manifests(self.c, "two")
        self.assertEqual(manifest["projects"][0]["test_commands"], [["npm", "test", "--", "with space"]])
        self.assertEqual(manifest["projects"][0]["source_sync"]["branches"], ["main", "preview"])
        self.assertNotIn("/operator/private", json.dumps(manifest))
        self.assertEqual(len(manifest["version"]), 64)
        with self.c.lock, self.c.store.transaction():
            node = self.c.store.get("nodes", "two")
            node.update(revoked=True, enabled=False)
            self.c.store.put("nodes", node)
        projects.initialize(self.c)
        self.assertTrue(self.c.store.get("nodes", "two")["revoked"])
        with self.assertRaises(PermissionError):
            projects.manifests(self.c, "two")
        self.assertEqual(projects.list_projects(self.c)["projects"][-1]["readiness"]["status"], "needs_workers")

    def test_edit_replaces_only_managed_grants_and_is_gated_during_jobs(self):
        project_id = self.create(test_command="npm test")["project"]["id"]
        projects.update(self.c, project_id, {"worker_ids": ["two"], "name": "Edited", "idempotency_key": "edit-1"})
        self.assertEqual(self.c.config["worker_projects"]["one"], ["fixture"])
        self.assertEqual(set(self.c.config["worker_projects"]["two"]), {"fixture", project_id})
        self.assertEqual(projects.update(self.c, project_id, {"worker_ids": ["two"], "name": "Edited", "idempotency_key": "edit-1"})["project"]["name"], "Edited")
        with self.c.lock, self.c.store.transaction():
            self.c.store.put("jobs", {"id": "job", "run_id": "run", "project": project_id, "status": "running"})
        with self.assertRaises(Conflict):
            projects.update(self.c, project_id, {"test_command": "cargo test"})
        with self.assertRaises(ValueError):
            projects.update(self.c, project_id, {"github_repo": "another/repo"})

    def test_readiness_requires_real_advertised_fresh_worker_and_safe_status(self):
        project_id = self.create(test_command="npm test")["project"]["id"]
        with self.c.lock, self.c.store.transaction():
            # Can be called by heartbeat inside its existing transaction.
            projects.record_worker_status(self.c, "one", {project_id: {"status": "error", "reason": "github_access"}})
        self.assertEqual(projects.list_projects(self.c)["projects"][-1]["readiness"]["status"], "connecting")
        projects.record_worker_status(self.c, "two", {project_id: {"status": "ready"}})
        self.assertNotIn(project_id, self.c.store.setting("project_enrollment:two", {}))
        with self.assertRaises(ValueError):
            projects.record_worker_status(self.c, "one", {project_id: {"status": "error", "reason": "private error token=secret"}})
        worker = self.c.store.get("workers", "one")
        worker["projects"].append(project_id)
        self.c.store.put("workers", worker)
        self.assertEqual(projects.list_projects(self.c)["projects"][-1]["readiness"]["status"], "ready")
        worker["last_seen"] -= 60
        self.c.store.put("workers", worker)
        self.assertEqual(projects.list_projects(self.c)["projects"][-1]["readiness"]["status"], "connecting")

    def test_fixture_is_identified_and_not_owner_editable(self):
        fixture = projects.list_projects(self.c)["projects"][0]
        self.assertFalse(fixture["managed"])
        self.assertEqual(fixture["kind"], "fixture")
        self.assertIn("Add project", fixture["readiness"]["message"])
        with self.assertRaises(ValueError):
            projects.update(self.c, "fixture", {"name": "Changed"})

    def test_preview_failure_prevents_durable_unverified_project(self):
        self.preview.return_value = {"available": False, "reason": "Existing login unavailable"}
        with self.assertRaisesRegex(ValueError, "Existing login"):
            self.create()
        self.assertEqual(self.c.store.setting("managed_projects", {}), {})


class PreviewTests(unittest.TestCase):
    def setUp(self):
        self.c = type("Config", (), {"config": {"project_management": {"github_cli": "/local/gh"}}})()

    def run_preview(self, values):
        outputs = [subprocess.CompletedProcess([], 0, json.dumps(value).encode()) for value in values]
        with patch("swarmhub.projects.shutil.which", return_value="/local/gh"), patch("swarmhub.projects.subprocess.run", side_effect=outputs) as run:
            result = projects.preview(self.c, {"github_repo": "https://github.com/owner/repo"})
        return result, run

    def test_real_git_metadata_and_manifest_suggestion_without_execution(self):
        package = base64.b64encode(json.dumps({"scripts": {"test": "vitest run"}}).encode()).decode()
        result, run = self.run_preview([
            {"full_name": "owner/repo", "name": "repo", "default_branch": "preview"},
            [{"name": "preview", "protected": False}], [{"name": "package.json", "type": "file"}],
            {"encoding": "base64", "content": package}])
        self.assertTrue(result["available"])
        self.assertEqual(result["default_branch"], "preview")
        self.assertEqual(result["suggested_test_command"], "npm test")
        for call in run.call_args_list:
            self.assertEqual(call.args[0][:5], ["/local/gh", "api", "--hostname", "github.com", call.args[0][4]])
            self.assertIs(call.kwargs["stderr"], subprocess.DEVNULL)
            self.assertNotIn("shell", call.kwargs)

    def test_failure_is_actionable_without_private_stderr_or_synthetic_branch(self):
        output = subprocess.CompletedProcess([], 1, b"", b"NEVER_PUBLISH credential")
        with patch("swarmhub.projects.shutil.which", return_value="/local/gh"), patch("swarmhub.projects.subprocess.run", return_value=output):
            result = projects.preview(self.c, {"github_repo": "owner/repo"})
        self.assertFalse(result["available"])
        self.assertEqual(result["branches"], [])
        self.assertIn("existing gh login", result["reason"])
        self.assertNotIn("NEVER_PUBLISH", json.dumps(result))

    def test_moved_repo_or_invalid_protection_never_becomes_enrollment(self):
        for values in ([{"full_name": "other/repo", "default_branch": "main"}],
                       [{"full_name": "owner/repo", "default_branch": "main"}, [{"name": "main", "protected": "false"}]]):
            with self.subTest(values=values):
                result, _ = self.run_preview(values)
                self.assertFalse(result["available"])


if __name__ == "__main__":
    unittest.main()
